// SPDX-License-Identifier: MIT-0
//! The Lua mods: each commands one squad and sends every unit of it an order every tick.
//!
//! In the contract shape one mod commands every group and runs the script query mix: per tick,
//! nearest-object, nearest-enemy and radius queries at the contract's rates. The `batch` script
//! asks each kind of query as one `regia.query_batch` against the host's shared index, built once
//! per tick for every mod from the published units; the `tables` script reads every position in
//! one `regia.positions` call and builds its own `regia.spatial_index` from them; the `per-unit`
//! script reads positions one unit at a time and scans its own position cache per query. The terrain probes of the mix run on
//! the host (`sim::target`).

use std::fmt::Write as _;

use regia_app::prelude::*;
use regia_core::math::{Rng, Vec3};
use regia_script_lua::{LuaLimits, LuaMods, LuaModsPlugin, ModFiles, ScriptValue, SharedRows};

use crate::config::{ArmyConfig, Script, Workers, contract_rate};
use crate::scene::{BATTLE_RADIUS, Unit, groups};
use crate::sim::{Counters, TickCensus};

/// The contract's script queries per tick at 200 and 400 craft: nearest object, nearest enemy
/// and radius.
pub const CONTRACT_QUERIES: [(f32, f32); 3] = [(35.710, 65.720), (45.495, 47.018), (3.498, 3.548)];

/// Radius of the contract's radius query, in metres (not measured by the contract; documented
/// default).
pub const QUERY_RADIUS: f32 = 60.0;

/// The goal picker every script starts with: a uniform point of the battle disc by rejection
/// sampling from the square around it. `draw` returns the next number in `[0, 1)`: `math.random`,
/// or the stream the contract VMs share ([`goal_random_preamble`]).
///
/// It uses only multiplication, addition and a comparison, so the goals depend on no
/// transcendental function and every platform computes the same ones.
const GOAL_POINT: &str = r#"
local function goal_point(draw)
  while true do
    local x, z = 2 * draw() - 1, 2 * draw() - 1
    if x * x + z * z <= 1 then return x * RADIUS, z * RADIUS end
  end
end
"#;

/// The squad script. `FIRST`, `STEP` and `COUNT` pick the mod's units; `RADIUS` bounds the patrol.
const SQUAD: &str = r#"
local units = {}
local goal_x, goal_z, age = 0, 0, 100000

function on_tick(dt)
  if #units == 0 then
    for i = FIRST, COUNT - 1, STEP do
      local e = regia.find("unit_" .. i)
      if e then units[#units + 1] = e end
    end
  end
  local n = #units
  if n == 0 then return end

  local px, pz, cx, cz = {}, {}, 0, 0
  for i = 1, n do
    local p = units[i]:position()
    px[i], pz[i] = p.x, p.z
    cx, cz = cx + p.x / n, cz + p.z / n
  end

  age = age + 1
  local dx, dz = goal_x - cx, goal_z - cz
  if age > 1200 or dx * dx + dz * dz < 900 then
    goal_x, goal_z = goal_point(math.random)
    age = 0
  end

  for i = 1, n do
    -- Keep 10 m from squad mates.
    local sx, sz = 0, 0
    for j = 1, n do
      if i ~= j then
        local ax, az = px[i] - px[j], pz[i] - pz[j]
        local d2 = ax * ax + az * az
        if d2 < 100 and d2 > 0.01 then
          sx, sz = sx + ax / d2 * 60, sz + az / d2 * 60
        end
      end
    end
    regia.emit("order", regia.vec3(goal_x + sx, 0, goal_z + sz), units[i])
  end
end
"#;

/// The per-unit contract script. `COUNT` and `GROUPS` describe the craft (`unit_i` is in group
/// `i % GROUPS`); `Q_OBJECT`, `Q_ENEMY` and `Q_RADIUS` are the per-tick query rates and
/// `QUERY_R` the radius query's reach.
const CONTRACT_PER_UNIT: &str = r#"
local units, group = {}, {}
local goals, ages = {}, {}
local acc = {0, 0, 0}
local cursor = math.floor(VM * COUNT / VMS)

local function due(k, rate)
  acc[k] = acc[k] + rate
  local q = math.floor(acc[k])
  acc[k] = acc[k] - q
  return q
end

function on_tick(dt)
  if #units == 0 then
    for i = 0, COUNT - 1 do
      local e = regia.find("unit_" .. i)
      if e then
        units[#units + 1] = e
        group[#units] = i % GROUPS
      end
    end
    for g = 0, GROUPS - 1 do goals[g], ages[g] = {0, 0}, 100000 end
  end
  local n = #units
  if n == 0 then return end

  local px, pz = {}, {}
  local cx, cz, cn = {}, {}, {}
  for g = 0, GROUPS - 1 do cx[g], cz[g], cn[g] = 0, 0, 0 end
  for i = 1, n do
    local p = units[i]:position()
    px[i], pz[i] = p.x, p.z
    local g = group[i]
    cx[g], cz[g], cn[g] = cx[g] + p.x, cz[g] + p.z, cn[g] + 1
  end

  for g = 0, GROUPS - 1 do
    ages[g] = ages[g] + 1
    if cn[g] > 0 then
      local dx, dz = goals[g][1] - cx[g] / cn[g], goals[g][2] - cz[g] / cn[g]
      if ages[g] > 1200 or dx * dx + dz * dz < 900 then
        goals[g], ages[g] = {goal_point(next_rand)}, 0
      end
    end
  end

  -- The query mix, asked for units in turn.
  local queries, found = 0, 0
  local function scan(k, rate, enemy, reach)
    for _ = 1, due(k, rate) do
      cursor = cursor % n + 1
      local best, best_d = nil, reach * reach
      local count = 0
      for j = 1, n do
        if j ~= cursor and (not enemy or group[j] ~= group[cursor]) then
          local ax, az = px[j] - px[cursor], pz[j] - pz[cursor]
          local d2 = ax * ax + az * az
          if k == 3 then
            if d2 <= best_d then count = count + 1 end
          elseif d2 < best_d then
            best, best_d = j, d2
          end
        end
      end
      if best then found = found + 1 end
      found = found + count
      queries = queries + 1
    end
  end
  scan(1, Q_OBJECT, false, 1000000)
  scan(2, Q_ENEMY, true, 300)
  scan(3, Q_RADIUS, false, QUERY_R)

  for i = VM + 1, n, VMS do
    local goal = goals[group[i]]
    -- A fixed slot in the group's formation around its goal.
    local slot = math.floor((i - 1) / GROUPS)
    local ox, oz = (slot % 5) * 10 - 20, math.floor(slot / 5) * 10
    regia.emit("order", regia.vec3(goal[1] + ox, 0, goal[2] + oz), units[i])
  end
  regia.emit("census", queries)
  regia.emit("found", found)
end
"#;

/// The table contract script: the same craft, rates, cursor and orders as [`CONTRACT_PER_UNIT`],
/// with the positions read into a table in one call and each query kind asked as one batch against
/// a spatial index the script rebuilds from that table every tick. Group `g` is mask bit `g`, so an
/// enemy query masks out its own bit. `regia.positions` and `index:build` are deprecated; this
/// script stays for comparisons with [`CONTRACT_BATCH`].
const CONTRACT_TABLES: &str = r#"
local units, group, masks, enemy = {}, {}, {}, {}
local goals, ages = {}, {}
local acc = {0, 0, 0}
local cursor = math.floor(VM * COUNT / VMS)
local xyz, out = {}, {}
local index = regia.spatial_index({cell = 32})
local ALL = 2 ^ GROUPS - 1
local specs = {
  {kind = "nearest", radius = 1000000, mask = ALL, from = {}},
  {kind = "nearest", radius = 300, masks = {}, from = {}},
  {kind = "within", radius = QUERY_R, mask = ALL, from = {}},
}

local function due(k, rate)
  acc[k] = acc[k] + rate
  local q = math.floor(acc[k])
  acc[k] = acc[k] - q
  return q
end

function on_tick(dt)
  if #units == 0 then
    for i = 0, COUNT - 1 do
      local e = regia.find("unit_" .. i)
      if e then
        local u = #units + 1
        units[u], group[u] = e, i % GROUPS
        masks[u] = 2 ^ group[u]
        enemy[u] = ALL - masks[u]
      end
    end
    for g = 0, GROUPS - 1 do goals[g], ages[g] = {0, 0}, 100000 end
  end
  local n = #units
  if n == 0 then return end

  regia.positions(units, xyz)
  local cx, cz, cn = {}, {}, {}
  for g = 0, GROUPS - 1 do cx[g], cz[g], cn[g] = 0, 0, 0 end
  for i = 1, n do
    local x = xyz[3 * i - 2]
    if x then
      local g = group[i]
      cx[g], cz[g], cn[g] = cx[g] + x, cz[g] + xyz[3 * i], cn[g] + 1
    end
  end

  for g = 0, GROUPS - 1 do
    ages[g] = ages[g] + 1
    if cn[g] > 0 then
      local dx, dz = goals[g][1] - cx[g] / cn[g], goals[g][2] - cz[g] / cn[g]
      if ages[g] > 1200 or dx * dx + dz * dz < 900 then
        goals[g], ages[g] = {goal_point(next_rand)}, 0
      end
    end
  end

  -- The query mix, asked for units in turn: one batch per kind.
  index:build(n, xyz, masks)
  local queries, found = 0, 0
  local function ask(k, rate)
    local spec = specs[k]
    local from, qmask = spec.from, spec.masks
    local q = due(k, rate)
    for i = 1, q do
      cursor = cursor % n + 1
      from[i] = cursor
      if qmask then qmask[i] = enemy[cursor] end
    end
    for i = #from, q + 1, -1 do from[i] = nil end
    if q > 0 then
      local _, hits = regia.query_batch(index, spec, out)
      found = found + hits
      queries = queries + q
    end
  end
  ask(1, Q_OBJECT)
  ask(2, Q_ENEMY)
  ask(3, Q_RADIUS)

  for i = VM + 1, n, VMS do
    local goal = goals[group[i]]
    -- A fixed slot in the group's formation around its goal.
    local slot = math.floor((i - 1) / GROUPS)
    local ox, oz = (slot % 5) * 10 - 20, math.floor(slot / 5) * 10
    regia.emit("order", regia.vec3(goal[1] + ox, 0, goal[2] + oz), units[i])
  end
  regia.emit("census", queries)
  regia.emit("found", found)
end
"#;

/// The batch contract script: [`CONTRACT_TABLES`] against the host's shared index
/// (`regia.shared_index()`), which the host builds from the published units once per tick for every
/// mod ([`share_rows`]). The group centroids come from `index:group_sum`, the same row-order sums the
/// table script adds up, so the goals and the state hashes do not change. Orders go out through
/// `regia.emit_vec3`, the same events with no vec3 userdata for the collector to free.
const CONTRACT_BATCH: &str = r#"
local units, group, enemy = {}, {}, {}
local goals, ages = {}, {}
local acc = {0, 0, 0}
local cursor = math.floor(VM * COUNT / VMS)
local out = {}
local index = regia.shared_index()
local ALL = 2 ^ GROUPS - 1
local specs = {
  {kind = "nearest", radius = 1000000, mask = ALL, from = {}},
  {kind = "nearest", radius = 300, masks = {}, from = {}},
  {kind = "within", radius = QUERY_R, mask = ALL, from = {}},
}

local function due(k, rate)
  acc[k] = acc[k] + rate
  local q = math.floor(acc[k])
  acc[k] = acc[k] - q
  return q
end

function on_tick(dt)
  if #units == 0 then
    for i = 0, COUNT - 1 do
      local e = regia.find("unit_" .. i)
      if e then
        local u = #units + 1
        units[u], group[u] = e, i % GROUPS
        enemy[u] = ALL - 2 ^ group[u]
      end
    end
    for g = 0, GROUPS - 1 do goals[g], ages[g] = {0, 0}, 100000 end
  end
  local n = #units
  if n == 0 then return end

  for g = 0, GROUPS - 1 do
    ages[g] = ages[g] + 1
    local sx, _, sz, cn = index:group_sum(g)
    if cn > 0 then
      local dx, dz = goals[g][1] - sx / cn, goals[g][2] - sz / cn
      if ages[g] > 1200 or dx * dx + dz * dz < 900 then
        goals[g], ages[g] = {goal_point(next_rand)}, 0
      end
    end
  end

  -- The query mix, asked for units in turn: one batch per kind.
  local queries, found = 0, 0
  local function ask(k, rate)
    local spec = specs[k]
    local from, qmask = spec.from, spec.masks
    local q = due(k, rate)
    for i = 1, q do
      cursor = cursor % n + 1
      from[i] = cursor
      if qmask then qmask[i] = enemy[cursor] end
    end
    for i = #from, q + 1, -1 do from[i] = nil end
    if q > 0 then
      local _, hits = regia.query_batch(index, spec, out)
      found = found + hits
      queries = queries + q
    end
  end
  ask(1, Q_OBJECT)
  ask(2, Q_ENEMY)
  ask(3, Q_RADIUS)

  for i = VM + 1, n, VMS do
    local goal = goals[group[i]]
    -- A fixed slot in the group's formation around its goal.
    local slot = math.floor((i - 1) / GROUPS)
    local ox, oz = (slot % 5) * 10 - 20, math.floor(slot / 5) * 10
    regia.emit_vec3("order", goal[1] + ox, 0, goal[2] + oz, units[i])
  end
  regia.emit("census", queries)
  regia.emit("found", found)
end
"#;

/// Draws from the single-VM `squad0` random stream so multi-VM contract runs assign the exact same
/// group goals and keep the contract state hashes unchanged while sharding queries and orders.
fn goal_random_preamble(seed: u64, vms: usize) -> String {
    if vms <= 1 {
        return "local function next_rand() return math.random() end\n".to_owned();
    }
    const DRAWS: usize = 512;
    let stream = "squad0".bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let mut rng = Rng::with_stream(seed, stream);
    let mut out = String::from("local GOAL_RAND = {");
    for i in 0..DRAWS {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{:?}", rng.f64());
    }
    out.push_str(
        "}\nlocal goal_rand_i = 0\n\
         local function next_rand()\n\
           goal_rand_i = goal_rand_i + 1\n\
           local v = GOAL_RAND[goal_rand_i]\n\
           if v ~= nil then return v end\n\
           return math.random()\n\
         end\n",
    );
    out
}

/// One mod per VM.
#[must_use]
pub fn plugin(config: &ArmyConfig) -> LuaModsPlugin {
    let vms = config.lua_vms.max(1);
    let rates = CONTRACT_QUERIES.map(|(at200, at400)| contract_rate(config.units, at200, at400));
    let vm_rates = if vms == 1 {
        rates
    } else {
        rates.map(|r| r / vms as f32)
    };
    let rand_preamble = if config.contract {
        goal_random_preamble(config.seed, vms)
    } else {
        String::new()
    };
    let mods = (0..config.lua_vms)
        .map(|vm| {
            let manifest = if config.lua_parallel {
                format!(
                    r#"(format_version: 2, id: "squad{vm}", name: "Squad {vm}", version: "1.0.0", entry: "main.lua", api_version: 1, parallel_tick: true)"#
                )
            } else {
                format!(
                    r#"(format_version: 1, id: "squad{vm}", name: "Squad {vm}", version: "1.0.0", entry: "main.lua", api_version: 1)"#
                )
            };
            let source = if config.contract {
                format!(
                    "local COUNT, GROUPS, RADIUS = {}, {}, {BATTLE_RADIUS}\n\
                     local VM, VMS = {vm}, {vms}\n\
                     local Q_OBJECT, Q_ENEMY, Q_RADIUS, QUERY_R = {:?}, {:?}, {:?}, {QUERY_RADIUS:?}\n{GOAL_POINT}{}{}",
                    config.units,
                    groups(config),
                    vm_rates[0],
                    vm_rates[1],
                    vm_rates[2],
                    rand_preamble,
                    match config.script {
                        Script::Batch => CONTRACT_BATCH,
                        Script::Tables => CONTRACT_TABLES,
                        Script::PerUnit => CONTRACT_PER_UNIT,
                    },
                )
            } else {
                format!(
                    "local FIRST, STEP, COUNT, RADIUS = {vm}, {vms}, {}, {BATTLE_RADIUS}\n{GOAL_POINT}{SQUAD}",
                    config.units
                )
            };
            ModFiles::from_map([
                ("luamod.ron".to_owned(), manifest),
                ("main.lua".to_owned(), source),
            ])
        })
        .collect();
    let per_mod = config.units.div_ceil(vms) as u32;
    let tick_workers = match config.workers {
        Workers::Threads(n) | Workers::Deterministic(n) => n,
        Workers::Default | Workers::Serial => 0,
    };
    LuaModsPlugin::new(mods)
        .with_seed(config.seed)
        .with_parallel_ticks(config.lua_parallel && config.workers != Workers::Serial)
        .with_tick_workers(tick_workers)
        .with_limits(LuaLimits {
            // A wall-clock limit would make the run depend on the machine.
            max_call_millis: 0,
            max_emits_per_call: per_mod + 16,
            max_emit_bytes_per_call: u64::from(per_mod + 16) * 256,
            // A single mod may own the whole army: the squad loop is quadratic.
            instruction_budget: u64::MAX / 4,
            ..LuaLimits::default()
        })
}

/// Publishes the mobile units to every mod as the host's shared rows (`regia.shared_index()`): row
/// `i + 1` is `unit_i`, in mask bit `i % groups`, the order and groups the contract scripts use.
pub fn share_rows(
    army: Option<Res<crate::scene::Army>>,
    config: Res<crate::scene::ArmyConfigRes>,
    mut mods: ResMut<LuaMods>,
) {
    let Some(army) = army else {
        return;
    };
    let config = &config.0;
    let groups = groups(config).max(1);
    let entities: Vec<u64> = army.0.iter().take(config.units).map(|e| e.to_bits()).collect();
    let masks = (0..entities.len()).map(|i| 1u64 << (i % groups)).collect();
    let rows = SharedRows::new(entities).with_masks(masks).with_cell(32.0);
    if let Err(error) = mods.set_shared_rows(Some(rows)) {
        tracing::warn!("army_bench: shared rows refused: {}", error.message);
    }
}

/// Turns the mods' `order` events into waypoints and their `census` events into the tick's
/// script query count.
pub fn take_orders(
    mut mods: ResMut<LuaMods>,
    mut units: Query<&mut Unit>,
    mut counters: ResMut<Counters>,
    mut census: ResMut<TickCensus>,
    digests: Option<ResMut<crate::order::Digests>>,
) {
    let _span = tracing::debug_span!("army_orders").entered();
    let events = mods.drain_emitted();
    if let Some(mut digests) = digests {
        // Callback and command order: the events as the mods sent them.
        for event in &events {
            digests.lua.add_bytes(event.mod_id.as_bytes());
            digests.lua.add_bytes(event.name.as_bytes());
            digests.lua.add(event.target.unwrap_or(u64::MAX));
            match &event.value {
                ScriptValue::Vec3(v) => v.iter().for_each(|c| digests.lua.add(u64::from(c.to_bits()))),
                ScriptValue::Number(n) => digests.lua.add(n.to_bits()),
                _ => {}
            }
        }
    }
    census.script_queries = 0;
    for event in events {
        if event.name == "census"
            && let ScriptValue::Number(n) = event.value
        {
            census.script_queries += n as u32;
            continue;
        }
        let (ScriptValue::Vec3(at), Some(target)) = (event.value, event.target) else {
            continue;
        };
        if event.name == "order"
            && let Some(entity) = Entity::try_from_bits(target)
            && let Ok(mut unit) = units.get_mut(entity)
        {
            unit.waypoint = Vec3::from_array(at);
            counters.orders += 1;
        }
    }
}
