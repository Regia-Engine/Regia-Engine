// SPDX-License-Identifier: MPL-2.0
//! A game-owned world for Lua mods: a plain `Vec` of entity slots, no ECS. Shared by the
//! `game_owned_world` example, the `mods_tick` bench and the `game_owned_world` test.
//!
//! The match: [`PLAYERS`] player mods each drive [`UNITS`] vehicles the game assigned to them and
//! tick in parallel; one serial referee mod fires short-lived shells, moves them and despawns
//! them. Entity bits are `generation << 32 | slot`; a freed slot is reused LIFO with the next
//! generation, so a stale handle is simply not alive.

#![allow(dead_code, reason = "each target that includes this file uses part of it")]

use std::collections::{BTreeMap, BTreeSet};

use regia_core::math::Vec3;
use regia_script_lua::{LuaLimits, LuaMods, ModFiles, ModWorld, ModWorldView, ScriptValue};

/// Player mods, one per player.
pub const PLAYERS: usize = 8;
/// Vehicles each player mod drives.
pub const UNITS: usize = 25;
/// Shells in flight at any time.
pub const SHELLS: usize = 100;
/// Ticks a shell lives unless it hits a vehicle first.
pub const SHELL_LIFE: usize = 20;
/// The fixed tick.
pub const DT: f64 = 1.0 / 30.0;

/// A generation no slot reaches: the host's handles to entities spawned in a running parallel tick
/// use it (`ModWorld` docs). A slot at the generation below it is retired instead of reused.
const RESERVED_GENERATION: u32 = u32::MAX;

/// One live entity.
#[derive(Debug, Clone, PartialEq)]
struct Entity {
    name: String,
    position: Vec3,
    /// The mod that may despawn it (`ModWorld::despawn`).
    owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Slot {
    generation: u32,
    entity: Option<Entity>,
}

/// A `Vec` of slots with a name index and an owner index, both ordered by slot, so lookups
/// answer the lowest slot first whatever order entities were spawned in.
#[derive(Debug, Clone, Default)]
pub struct MatchWorld {
    slots: Vec<Slot>,
    free: Vec<u32>,
    by_name: BTreeMap<String, BTreeSet<u32>>,
    by_owner: BTreeMap<String, BTreeSet<u32>>,
}

fn bits(generation: u32, slot: u32) -> u64 {
    (u64::from(generation) << 32) | u64::from(slot)
}

fn split(bits: u64) -> (u32, u32) {
    ((bits >> 32) as u32, bits as u32)
}

impl MatchWorld {
    /// The match at tick 0: `PLAYERS × UNITS` vehicles named `p<player>.v<unit>`, in two lines
    /// facing each other. The game spawned them, so no mod owns them (`ModWorld::owned` is what a
    /// mod spawned, and a reload despawns it); mod `player<player>` drives them by name.
    #[must_use]
    pub fn new() -> Self {
        let mut world = Self::default();
        for player in 1..=PLAYERS {
            let side = if player % 2 == 0 { 40.0 } else { -40.0 };
            for unit in 1..=UNITS {
                let at = Vec3::new(side, 0.0, (player * UNITS + unit) as f32 * 0.8 - 100.0);
                world.insert(vehicle_name(player, unit), at, None);
            }
        }
        world
    }

    fn insert(&mut self, name: String, position: Vec3, owner: Option<String>) -> Option<u64> {
        let slot = match self.free.pop() {
            Some(slot) => slot,
            None => {
                let slot = u32::try_from(self.slots.len()).ok()?;
                self.slots.push(Slot {
                    generation: 0,
                    entity: None,
                });
                slot
            }
        };
        let entry = self.slots.get_mut(slot as usize)?;
        entry.generation += 1;
        self.by_name.entry(name.clone()).or_default().insert(slot);
        if let Some(owner) = &owner {
            self.by_owner.entry(owner.clone()).or_default().insert(slot);
        }
        entry.entity = Some(Entity {
            name,
            position,
            owner,
        });
        Some(bits(entry.generation, slot))
    }

    fn get(&self, entity: u64) -> Option<&Entity> {
        let (generation, slot) = split(entity);
        let entry = self.slots.get(slot as usize)?;
        (entry.generation == generation)
            .then_some(entry.entity.as_ref())
            .flatten()
    }

    fn get_mut(&mut self, entity: u64) -> Option<&mut Entity> {
        let (generation, slot) = split(entity);
        let entry = self.slots.get_mut(slot as usize)?;
        if entry.generation != generation {
            return None;
        }
        entry.entity.as_mut()
    }

    fn live_bits(&self, slot: u32) -> u64 {
        bits(self.slots[slot as usize].generation, slot)
    }

    /// Live entities.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.entity.is_some()).count()
    }

    /// Live entities called `name`.
    #[must_use]
    pub fn count_named(&self, name: &str) -> usize {
        self.by_name.get(name).map_or(0, BTreeSet::len)
    }

    /// The position of the entity called `name` (the lowest slot of several).
    #[must_use]
    pub fn position_of(&self, name: &str) -> Option<Vec3> {
        let slot = *self.by_name.get(name)?.first()?;
        self.slots[slot as usize].entity.as_ref().map(|e| e.position)
    }

    /// Every live entity called `name`, in slot order.
    #[must_use]
    pub fn named(&self, name: &str) -> Vec<u64> {
        self.by_name
            .get(name)
            .map(|set| set.iter().map(|slot| self.live_bits(*slot)).collect())
            .unwrap_or_default()
    }

    /// A digest of every slot: generation, name, owner and position bits. Two worlds with the same
    /// hash went through the same spawns, despawns and moves.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for (slot, entry) in self.slots.iter().enumerate() {
            hasher.update(&(slot as u64).to_le_bytes());
            hasher.update(&entry.generation.to_le_bytes());
            if let Some(e) = &entry.entity {
                hasher.update(e.name.as_bytes());
                hasher.update(&[0]);
                hasher.update(e.owner.as_deref().unwrap_or("").as_bytes());
                hasher.update(&[0]);
                for axis in e.position.to_array() {
                    hasher.update(&axis.to_bits().to_le_bytes());
                }
            }
        }
        hasher.finalize().to_hex()[..16].to_owned()
    }
}

impl ModWorld for MatchWorld {
    fn find(&mut self, name: &str) -> Option<u64> {
        let slot = *self.by_name.get(name)?.first()?;
        Some(self.live_bits(slot))
    }

    fn find_except(&mut self, name: &str, except: &[u64]) -> Option<u64> {
        ModWorldView::find_except(self, name, except)
    }

    fn find_cost(&mut self) -> u64 {
        // An indexed lookup: the charge is for the probe, not the world's size.
        1
    }

    fn alive(&mut self, entity: u64) -> bool {
        self.get(entity).is_some()
    }

    fn name(&mut self, entity: u64) -> Option<String> {
        self.get(entity).map(|e| e.name.clone())
    }

    fn position(&mut self, entity: u64) -> Option<Vec3> {
        self.get(entity).map(|e| e.position)
    }

    fn set_position(&mut self, entity: u64, position: Vec3) -> bool {
        match self.get_mut(entity) {
            Some(e) => {
                e.position = position;
                true
            }
            None => false,
        }
    }

    fn spawn(&mut self, owner: &str, name: &str, position: Vec3) -> Option<u64> {
        self.insert(name.to_owned(), position, Some(owner.to_owned()))
    }

    fn despawn(&mut self, owner: &str, entity: u64) -> bool {
        if self.get(entity).and_then(|e| e.owner.as_deref()) != Some(owner) {
            return false;
        }
        let (_, slot) = split(entity);
        let Some(e) = self.slots[slot as usize].entity.take() else {
            return false;
        };
        if let Some(set) = self.by_name.get_mut(&e.name) {
            set.remove(&slot);
            if set.is_empty() {
                self.by_name.remove(&e.name);
            }
        }
        if let Some(set) = self.by_owner.get_mut(owner) {
            set.remove(&slot);
        }
        if self.slots[slot as usize].generation < RESERVED_GENERATION - 1 {
            self.free.push(slot);
        }
        true
    }

    fn owned(&mut self, owner: &str) -> Vec<u64> {
        ModWorldView::owned(self, owner)
    }

    fn owned_count(&mut self, owner: &str) -> usize {
        self.by_owner.get(owner).map_or(0, BTreeSet::len)
    }

    fn view(&mut self) -> Option<&dyn ModWorldView> {
        Some(self)
    }
}

/// The read-only half: what the mods of a parallel group read at the same time. Every answer
/// equals the `ModWorld` method of the same name.
impl ModWorldView for MatchWorld {
    fn find_except(&self, name: &str, except: &[u64]) -> Option<u64> {
        self.by_name
            .get(name)?
            .iter()
            .map(|slot| self.live_bits(*slot))
            .find(|bits| !except.contains(bits))
    }

    fn find_cost(&self) -> u64 {
        1
    }

    fn alive(&self, entity: u64) -> bool {
        self.get(entity).is_some()
    }

    fn name(&self, entity: u64) -> Option<String> {
        self.get(entity).map(|e| e.name.clone())
    }

    fn position(&self, entity: u64) -> Option<Vec3> {
        self.get(entity).map(|e| e.position)
    }

    fn owned(&self, owner: &str) -> Vec<u64> {
        self.by_owner
            .get(owner)
            .map(|set| set.iter().map(|slot| self.live_bits(*slot)).collect())
            .unwrap_or_default()
    }

    fn owns(&self, owner: &str, entity: u64) -> bool {
        self.get(entity).and_then(|e| e.owner.as_deref()) == Some(owner)
    }

    fn owned_count(&self, owner: &str) -> usize {
        self.by_owner.get(owner).map_or(0, BTreeSet::len)
    }
}

/// The name of vehicle `unit` of `player` (both from 1).
#[must_use]
pub fn vehicle_name(player: usize, unit: usize) -> String {
    format!("p{player}.v{unit:02}")
}

/// The mod id of `player` (from 1). Player mods sort before the referee, so they form one group
/// that runs before it.
#[must_use]
pub fn player_id(player: usize) -> String {
    format!("player{player}")
}

/// How the scripts reach the world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Calls {
    /// `regia.positions` / `regia.set_positions`: one call per list.
    Batch,
    /// `e:position()` / `e:set_position(v)`: one call per entity.
    Handle,
}

/// How a player steers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steer {
    /// Toward the nearest enemy vehicle: reads the other players' writes of the tick, so a
    /// parallel group differs from a serial tick (ADR-16075), though not between thread counts.
    Chase,
    /// Away from shells, by the referee's writes only: every vehicle is still read, but the moves
    /// do not depend on another player's moves of the tick, so parallel equals serial.
    Dodge,
}

/// One mod's files: manifest plus `main.lua` (`head` defines the constants the body reads).
#[must_use]
pub fn mod_files(id: &str, parallel: bool, head: &str, body: &str) -> ModFiles {
    let manifest = format!(
        r#"(format_version: 2, id: "{id}", name: "{id}", version: "1.0.0", entry: "main.lua", api_version: 1, parallel_tick: {parallel})"#
    );
    ModFiles::from_map([
        ("luamod.ron".to_owned(), manifest),
        ("main.lua".to_owned(), format!("{head}\n{body}")),
    ])
}

/// The eight player mods (`parallel_tick: true`) and the referee (serial).
#[must_use]
pub fn match_mods(calls: Calls, steer: Steer) -> Vec<ModFiles> {
    let player = match calls {
        Calls::Batch => PLAYER_BATCH,
        Calls::Handle => PLAYER_HANDLE,
    };
    let referee = match calls {
        Calls::Batch => REFEREE_BATCH,
        Calls::Handle => REFEREE_HANDLE,
    };
    let chase = steer == Steer::Chase;
    let mut mods: Vec<ModFiles> = (1..=PLAYERS)
        .map(|p| {
            let head = format!(
                "local PLAYER, PLAYERS, UNITS, CHASE = {p}, {PLAYERS}, {UNITS}, {chase}\n{PLAYER_COMMON}"
            );
            mod_files(&player_id(p), true, &head, player)
        })
        .collect();
    let head = format!(
        "local PLAYERS, UNITS, SHELLS, LIFE = {PLAYERS}, {UNITS}, {SHELLS}, {SHELL_LIFE}\n{REFEREE_COMMON}"
    );
    mods.push(mod_files("referee", false, &head, referee));
    mods
}

/// A host with the match mods loaded into `world`. `workers`: `None` ticks every mod serially.
pub fn match_host(
    world: &mut MatchWorld,
    calls: Calls,
    steer: Steer,
    workers: Option<usize>,
) -> Result<LuaMods, String> {
    let limits = LuaLimits {
        instruction_budget: 50_000_000,
        // A loaded machine must not trip the wall-clock watchdog.
        max_call_millis: 600_000,
        // The referee's first tick fires every shell at once.
        max_spawns_per_call: SHELLS as u32,
        ..LuaLimits::default()
    };
    let mut host = LuaMods::new(7, limits);
    for files in match_mods(calls, steer) {
        host.load(files, world).map_err(|e| e.to_string())?;
    }
    host.set_parallel_ticks(workers.is_some());
    host.set_tick_workers(workers.unwrap_or(0));
    Ok(host)
}

/// What the game publishes before each tick (`regia.snapshot()`): the shells in flight, so the
/// players can read them without knowing the referee's handles.
pub fn publish(host: &mut LuaMods, world: &mut MatchWorld) -> Result<(), String> {
    let shells = world
        .named("shell")
        .into_iter()
        .map(ScriptValue::Entity)
        .collect();
    let snapshot = ScriptValue::Map(BTreeMap::from([("shells".to_owned(), ScriptValue::List(shells))]));
    host.publish_snapshot(world, snapshot)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// One fixed tick of the match: publish, then every mod's `on_tick`.
pub fn tick(host: &mut LuaMods, world: &mut MatchWorld) -> Result<(), String> {
    publish(host, world)?;
    host.call_tick(world, DT);
    Ok(())
}

/// Every player's vehicles and the list of every vehicle, found by name once.
const PLAYER_COMMON: &str = r#"
local mine, all, team = {}, {}, {}
local every, nxt = {}, {}
local probe = 0
function on_start()
  for p = 1, PLAYERS do
    for u = 1, UNITS do
      local e = regia.find(string.format("p%d.v%02d", p, u))
      all[#all + 1] = e
      team[#all] = p % 2
      if p == PLAYER then mine[#mine + 1] = e end
    end
  end
end

-- Steering of unit i at (x, y, z) from `every` (all vehicle positions) and `shells`.
local sqrt = math.sqrt
local function steer(i, x, y, z, shells, nshells, dt)
  local tx, tz = 0, 0
  if CHASE then
    -- The nearest enemy of 16 sampled, rotating every tick.
    local best, my = 1e30, PLAYER % 2
    for k = 1, 16 do
      local j = (i * 7 + k * 13 + probe) % #all + 1
      if team[j] ~= my then
        local b = j * 3
        local ex, ez = every[b - 2], every[b]
        if ex then
          local dx, dz = ex - x, ez - z
          local d = dx * dx + dz * dz
          if d < best then best, tx, tz = d, dx, dz end
        end
      end
    end
  else
    tx = (PLAYER % 2 == 0) and -1 or 1
  end
  -- Away from shells within 6 m.
  for s = 1, nshells, 3 do
    local sx, sz = shells[s], shells[s + 2]
    if sx then
      local dx, dz = x - sx, z - sz
      local d = dx * dx + dz * dz
      if d < 36 and d > 0.0001 then tx, tz = tx + dx * 4 / d, tz + dz * 4 / d end
    end
  end
  local long = sqrt(tx * tx + tz * tz)
  local k = long > 0 and 6 * dt / long or 0
  return x + tx * k, y, z + tz * k
end
"#;

/// A player through batch calls: two reads of the whole world (every vehicle, every shell), one
/// write of its own vehicles.
const PLAYER_BATCH: &str = r#"
local sxyz = {}
function on_tick(dt)
  probe = probe + 1
  local snap = regia.snapshot()
  local shells = snap and snap.shells or {}
  regia.positions(all, every)
  regia.positions(shells, sxyz)
  for u = 1, #mine do
    local j = (PLAYER - 1) * UNITS + u
    local b = j * 3
    local b2 = u * 3
    nxt[b2 - 2], nxt[b2 - 1], nxt[b2] = steer(j, every[b - 2], every[b - 1], every[b], sxyz, #shells * 3, dt)
  end
  regia.set_positions(mine, nxt)
end
"#;

/// A player through handle calls: one call per entity read and per vehicle moved.
const PLAYER_HANDLE: &str = r#"
local sxyz = {}
function on_tick(dt)
  probe = probe + 1
  local snap = regia.snapshot()
  local shells = snap and snap.shells or {}
  for j = 1, #all do
    local p = all[j]:position()
    local b = j * 3
    every[b - 2], every[b - 1], every[b] = p.x, p.y, p.z
  end
  for k = 1, #shells do
    local p = shells[k]:position()
    local b = k * 3
    if p then sxyz[b - 2], sxyz[b - 1], sxyz[b] = p.x, p.y, p.z else sxyz[b - 2] = nil end
  end
  for u = 1, #mine do
    local j = (PLAYER - 1) * UNITS + u
    local b = j * 3
    local x, y, z = steer(j, every[b - 2], every[b - 1], every[b], sxyz, #shells * 3, dt)
    mine[u]:set_position(regia.vec3(x, y, z))
  end
end
"#;

/// The referee: every vehicle, and `SHELLS` shells it fires, moves and despawns.
const REFEREE_COMMON: &str = r#"
local vehicles, vxyz = {}, {}
local shells, life, vel, sxyz = {}, {}, {}, {}
local tick = 0
hits = 0
function on_start()
  for p = 1, PLAYERS do
    for u = 1, UNITS do vehicles[#vehicles + 1] = regia.find(string.format("p%d.v%02d", p, u)) end
  end
end

-- Shell `k` fired from a vehicle chosen by tick and slot, toward the other side.
local function fire(k, age)
  local j = (tick * 7 + k * 13) % #vehicles + 1
  local b = j * 3
  local x, y, z = vxyz[b - 2] or 0, vxyz[b - 1] or 0, vxyz[b] or 0
  -- Odd players stand at -x and fire toward +x.
  local dir = (math.floor((j - 1) / UNITS) % 2 == 0) and 1 or -1
  shells[k] = regia.spawn("shell", regia.vec3(x, y + 1, z))
  life[k] = LIFE - age
  vel[k] = dir * (20 + (k % 5))
  local s = k * 3
  sxyz[s - 2], sxyz[s - 1], sxyz[s] = x, y + 1, z
end

-- Whether a shell at (x, z) hits one of 8 vehicles sampled near its slot.
local function hit(k, x, z)
  for n = 1, 8 do
    local j = (k * 11 + n * 29 + tick) % #vehicles + 1
    local b = j * 3
    local vx, vz = vxyz[b - 2], vxyz[b]
    if vx and (vx - x) * (vx - x) + (vz - z) * (vz - z) < 2.25 then return true end
  end
  return false
end
"#;

/// The referee through batch calls.
const REFEREE_BATCH: &str = r#"
function on_tick(dt)
  tick = tick + 1
  regia.positions(vehicles, vxyz)
  if tick == 1 then
    for k = 1, SHELLS do fire(k, k % LIFE) end
    return
  end
  regia.positions(shells, sxyz)
  for k = 1, SHELLS do
    local s = k * 3
    local x, z = sxyz[s - 2], sxyz[s]
    life[k] = life[k] - 1
    local struck = x and hit(k, x, z)
    if struck then hits = hits + 1 end
    if life[k] <= 0 or struck or not x then
      shells[k]:despawn()
      fire(k, 0)
    else
      sxyz[s - 2] = x + vel[k] * dt
    end
  end
  regia.set_positions(shells, sxyz)
end
"#;

/// The referee through handle calls.
const REFEREE_HANDLE: &str = r#"
function on_tick(dt)
  tick = tick + 1
  for j = 1, #vehicles do
    local p = vehicles[j]:position()
    local b = j * 3
    vxyz[b - 2], vxyz[b - 1], vxyz[b] = p.x, p.y, p.z
  end
  if tick == 1 then
    for k = 1, SHELLS do fire(k, k % LIFE) end
    return
  end
  for k = 1, SHELLS do
    local s = k * 3
    local p = shells[k]:position()
    life[k] = life[k] - 1
    local struck = p and hit(k, p.x, p.z)
    if struck then hits = hits + 1 end
    if life[k] <= 0 or struck or not p then
      shells[k]:despawn()
      fire(k, 0)
    else
      shells[k]:set_position(regia.vec3(p.x + vel[k] * dt, p.y, p.z))
    end
  end
end
"#;
