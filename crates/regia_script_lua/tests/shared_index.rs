// SPDX-License-Identifier: MPL-2.0
//! The host's shared index (`regia.shared_index()`, ADR-16193): one snapshot per tick that every
//! mod reads, answering `regia.query_batch` exactly as an index the script builds from
//! `regia.positions` does, with group sums that equal the script's own sums.

#[expect(dead_code, reason = "this file builds its own manifests and host")]
mod common;

use common::TestWorld;
use regia_core::math::Vec3;
use regia_script_lua::{LuaLimits, LuaMods, ModFiles, ModStatus, NoWorld, ScriptValue, SharedRows};

/// Rows of the test scene.
const ROWS: usize = 240;
/// Groups: row `i` is in mask bit `i % GROUPS`.
const GROUPS: usize = 5;
/// Every row whose 0-based index is a multiple of this has despawned before the tick.
const HOLE: usize = 23;
/// Grid cell edge of both indexes.
const CELL: f32 = 16.0;

fn files(id: &str, parallel: bool, main: &str) -> ModFiles {
    ModFiles::from_map([
        (
            "luamod.ron".to_owned(),
            format!(
                r#"(format_version: 2, id: "{id}", name: "{id}", version: "1.0.0", entry: "main.lua", api_version: 1, parallel_tick: {parallel})"#
            ),
        ),
        ("main.lua".to_owned(), main.to_owned()),
    ])
}

fn limits() -> LuaLimits {
    LuaLimits {
        // A loaded test machine must not trip the wall-clock watchdog.
        max_call_millis: 600_000,
        max_emits_per_call: 64,
        max_emit_bytes_per_call: 1 << 24,
        ..LuaLimits::default()
    }
}

/// A world of `ROWS` units named `u_<i>` at fixed, uneven spots; returns it and the rows in order.
/// [`despawn_holes`] removes some of them once the mods have found them.
fn world() -> (TestWorld, Vec<u64>) {
    let mut world = TestWorld::default();
    let mut seed: u64 = 11;
    let mut next = |range: i64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) % (2 * range as u64 + 1)) as i64 - range
    };
    let rows = (0..ROWS)
        .map(|i| {
            // Fractions make the sums depend on the order they are added in.
            let p = Vec3::new(
                next(120) as f32 + 0.1 * (i % 9) as f32,
                (i % 4) as f32 * 0.25,
                next(120) as f32 - 0.3 * (i % 7) as f32,
            );
            world.add(&format!("u_{i}"), p)
        })
        .collect::<Vec<_>>();
    (world, rows)
}

/// Despawns every row whose 0-based index is a multiple of [`HOLE`].
fn despawn_holes(world: &mut TestWorld, rows: &[u64]) {
    for (i, id) in rows.iter().enumerate() {
        if i % HOLE == 0 {
            world.entities.remove(id);
        }
    }
}

fn shared_rows(rows: &[u64]) -> SharedRows {
    let masks = (0..rows.len()).map(|i| 1u64 << (i % GROUPS)).collect();
    SharedRows::new(rows.to_vec()).with_masks(masks).with_cell(CELL)
}

/// The query mix both scripts ask, and how each emits its answers and group sums.
const ASK: &str = r#"
local ROWS, GROUPS = 240, 5
local ALL = 2 ^ GROUPS - 1
local from, at, dirs, qmask = {}, {}, {}, {}
for i = 1, ROWS do from[i] = i; qmask[i] = ALL - 2 ^ ((i - 1) % GROUPS) end
for i = 1, 40 do
  at[2 * i - 1], at[2 * i] = (i * 37) % 200 - 100, (i * 53) % 200 - 100
  dirs[2 * i - 1], dirs[2 * i] = 1, i % 3 - 1
end
local out, rows, measures = {}, {}, {}
local specs = {
  near = {kind = "nearest", from = from, radius = 60, masks = qmask},
  far = {kind = "nearest", at = at, radius = 1000000, mask = ALL},
  within = {kind = "within", from = from, radius = 18, mask = ALL},
  sector = {kind = "sector", at = at, dirs = dirs, cos_half = 0.6, radius = 70},
}
local order = {"near", "far", "within", "sector"}
local function ask(index)
  for _, name in ipairs(order) do
    local spec = specs[name]
    spec.rows, spec.measures = rows, measures
    local _, total = regia.query_batch(index, spec, out)
    regia.emit(name, table.concat(out, ",") .. "|" .. table.concat(rows, ",") .. "|" ..
      table.concat(measures, ",") .. "|" .. total)
  end
end
"#;

/// Reads the positions into a table, sums the groups in row order and builds its own index.
fn tables_script() -> String {
    format!(
        r#"{ASK}
local units = {{}}
for i = 0, ROWS - 1 do units[i + 1] = regia.find("u_" .. i) or 0 end
local xyz, masks = {{}}, {{}}
for i = 1, ROWS do masks[i] = 2 ^ ((i - 1) % GROUPS) end
local index = regia.spatial_index({{cell = {CELL}}})
function on_tick(dt)
  regia.positions(units, xyz)
  local sums = {{}}
  for g = 0, GROUPS - 1 do
    local sx, sy, sz, n = 0, 0, 0, 0
    for i = g + 1, ROWS, GROUPS do
      local x = xyz[3 * i - 2]
      if x then sx, sy, sz, n = sx + x, sy + xyz[3 * i - 1], sz + xyz[3 * i], n + 1 end
    end
    sums[#sums + 1] = string.format("%.17g,%.17g,%.17g,%d", sx, sy, sz, n)
  end
  regia.emit("sums", table.concat(sums, ";"))
  local p = {{}}
  for _, row in ipairs({{1, 2, 24, 240}}) do
    local x, y, z = xyz[3 * row - 2], xyz[3 * row - 1], xyz[3 * row]
    p[#p + 1] = x and string.format("%.17g,%.17g,%.17g", x, y, z) or "nil"
  end
  regia.emit("rows", table.concat(p, ";"))
  index:build(ROWS, xyz, masks)
  ask(index)
end
"#
    )
}

/// Reads the host's shared index: no position table, no build.
fn shared_script() -> String {
    format!(
        r#"{ASK}
local index = regia.shared_index()
function on_tick(dt)
  assert(index:count() == ROWS, tostring(index:count()))
  local sums = {{}}
  for g = 0, GROUPS - 1 do
    local sx, sy, sz, n = index:group_sum(g)
    sums[#sums + 1] = string.format("%.17g,%.17g,%.17g,%d", sx, sy, sz, n)
  end
  regia.emit("sums", table.concat(sums, ";"))
  local p = {{}}
  for _, row in ipairs({{1, 2, 24, 240}}) do
    local x, y, z = index:position(row)
    p[#p + 1] = x and string.format("%.17g,%.17g,%.17g", x, y, z) or "nil"
  end
  regia.emit("rows", table.concat(p, ";"))
  ask(index)
end
"#
    )
}

/// Loads `count` copies of `main` (ids `m0..`), ticks twice and returns each mod's last answers.
fn run(main: &str, count: usize, parallel: bool, workers: usize) -> Vec<Vec<(String, String)>> {
    let (mut world, rows) = world();
    let mut host = LuaMods::new(1, limits());
    host.set_shared_rows(Some(shared_rows(&rows)))
        .expect("the rows are valid");
    for m in 0..count {
        host.load(files(&format!("m{m}"), parallel, main), &mut world)
            .expect("the mod loads");
    }
    despawn_holes(&mut world, &rows);
    host.set_parallel_ticks(parallel);
    host.set_tick_workers(workers);
    let mut answers = Vec::new();
    for _ in 0..2 {
        host.call_tick(&mut world, 1.0 / 60.0);
        answers = vec![Vec::new(); count];
        for event in host.drain_emitted() {
            let m: usize = event.mod_id[1..].parse().expect("an m<N> id");
            match event.value {
                ScriptValue::String(s) => answers[m].push((event.name, s)),
                other => panic!("{} sent {other:?}", event.name),
            }
        }
    }
    for m in 0..count {
        let module = host.get(&format!("m{m}")).expect("loaded");
        assert_eq!(
            module.status(),
            &ModStatus::Active,
            "{:?}",
            module.errors().last()
        );
    }
    let stats = host.shared_stats();
    assert_eq!(stats.rows, ROWS as u64);
    assert_eq!(stats.placed, (ROWS - ROWS.div_ceil(HOLE)) as u64);
    assert_eq!(stats.builds, 2, "one build per tick, whatever the mod count");
    answers
}

#[test]
fn the_shared_index_answers_as_the_script_built_index_does() {
    let tables = run(&tables_script(), 1, false, 1);
    let shared = run(&shared_script(), 1, false, 1);
    assert_eq!(shared[0].len(), 6);
    assert_eq!(shared, tables);
    let sums = &shared[0][0].1;
    assert!(sums.split(';').all(|g| !g.ends_with(",0")), "{sums}");
    assert!(shared[0][1].1.starts_with("nil;"), "row 1 has despawned");
}

#[test]
fn every_mod_reads_the_same_snapshot_serial_or_parallel() {
    let serial = run(&shared_script(), 6, false, 1);
    for workers in [1, 2, 4, 8] {
        let parallel = run(&shared_script(), 6, true, workers);
        assert_eq!(parallel, serial, "{workers} workers");
    }
    assert!(serial.iter().all(|answers| answers == &serial[0]));
}

#[test]
fn the_shared_index_without_rows_is_refused() {
    let mut host = LuaMods::new(1, limits());
    let source = r#"
local index = regia.shared_index()
assert(index:count() == 0)
local ok, e = pcall(regia.query_batch, index, {kind = "within", at = {0, 0}, radius = 1})
assert(not ok and tostring(e):find("shared index has no rows yet", 1, true), tostring(e))
assert(not pcall(index.position, index, 1))
assert(not pcall(index.group_sum, index, 64))
"#;
    host.load(files("empty", false, source), &mut NoWorld)
        .expect("the checks pass");
}

#[test]
fn bad_shared_rows_are_refused() {
    let mut host = LuaMods::new(1, limits());
    for rows in [
        SharedRows::new(vec![1, 2]).with_masks(vec![1, 2, 4]),
        SharedRows::new(vec![1]).with_radius(-1.0),
        SharedRows::new(vec![1]).with_radius(f32::NAN),
        SharedRows::new(vec![1]).with_cell(0.0),
        SharedRows::new(vec![1]).with_cell(f32::INFINITY),
    ] {
        let err = host.set_shared_rows(Some(rows.clone())).expect_err("refused");
        assert_eq!(err.code.code(), "lua_bad_value", "{rows:?}");
    }
    assert!(host.shared_rows().is_none());
    host.set_shared_rows(Some(SharedRows::new(vec![1])))
        .expect("valid");
    assert!(host.shared_rows().is_some());
    host.set_shared_rows(None).expect("clearing is always valid");
    assert!(host.shared_rows().is_none());
}

/// `regia.emit_vec3` sends what `regia.emit` with a `regia.vec3` sends, under the same caps, and
/// builds no vec3 userdata.
#[test]
fn emit_vec3_matches_emit_with_a_vec3_and_builds_none() {
    let (mut world, rows) = world();
    let mut host = LuaMods::new(1, limits());
    let body = |send: &str| {
        format!(
            r#"
local units = {{}}
for i = 0, 69 do units[i + 1] = regia.find("u_" .. i) end
function on_tick(dt)
  local refused = 0
  for i = 1, 70 do
    local ok = pcall(function() {send} end)
    if not ok then refused = refused + 1 end
  end
  local ok, e = pcall(function() regia.emit_vec3("bad", 0, 0, 0, 5) end)
  assert(not ok and tostring(e):find("the target must be an entity", 1, true), tostring(e))
  assert(refused == 6, tostring(refused))
end
"#
        )
    };
    let with_vec3 = body(r#"regia.emit("order", regia.vec3(i * 0.5, -i, 1 / 3), units[i])"#);
    let direct = body(r#"regia.emit_vec3("order", i * 0.5, -i, 1 / 3, units[i])"#);
    host.load(files("vec3", false, &with_vec3), &mut world)
        .expect("the mod loads");
    host.load(files("direct", false, &direct), &mut world)
        .expect("the mod loads");
    host.call_tick(&mut world, 1.0 / 60.0);
    let events = host.drain_emitted();
    let sent = |id: &str| {
        events
            .iter()
            .filter(|e| e.mod_id == id)
            .map(|e| (e.name.clone(), e.value.clone(), e.target))
            .collect::<Vec<_>>()
    };
    let (by_vec3, by_direct) = (sent("vec3"), sent("direct"));
    assert_eq!(by_vec3.len(), 64, "a call may emit 64 events");
    assert_eq!(by_direct, by_vec3);
    assert_eq!(by_direct[3].2, Some(rows[3]));
    for id in ["vec3", "direct"] {
        let module = host.get(id).expect("loaded");
        assert_eq!(
            module.status(),
            &ModStatus::Active,
            "{:?}",
            module.errors().last()
        );
    }

    let mut host = LuaMods::new(1, limits());
    host.load(files("direct", false, &direct), &mut world)
        .expect("the mod loads");
    let before = regia_script_lua::vec3_userdata_creates();
    host.call_tick(&mut world, 1.0 / 60.0);
    assert_eq!(regia_script_lua::vec3_userdata_creates(), before);
    assert_eq!(host.drain_emitted().len(), 64);
}

#[test]
fn the_old_calls_log_one_deprecation_line_each() {
    let (mut world, _) = world();
    let mut host = LuaMods::new(1, limits());
    let source = r#"
local units, xyz = {regia.find("u_1")}, {}
local index = regia.spatial_index()
function on_tick(dt)
  regia.positions(units, xyz)
  index:build(1, xyz)
end
"#;
    host.load(files("old", false, source), &mut world)
        .expect("the mod loads");
    for _ in 0..3 {
        host.call_tick(&mut world, 1.0 / 60.0);
    }
    let log = host.get("old").expect("loaded").log();
    let positions = log.iter().filter(|l| l.contains("regia.positions")).count();
    let build = log.iter().filter(|l| l.contains("index:build")).count();
    assert_eq!((positions, build), (1, 1), "{log:?}");
    assert!(
        log.iter()
            .all(|l| !l.contains("regia.positions") || l.contains("regia.shared_index"))
    );
}

/// An entity target is the handle's bits, read without a liveness test: a handle whose entity has
/// despawned, or whose slot a new entity now holds, still names the old entity, never the new one,
/// and the target equals the entity value the same handle converts to. Anything that is not an
/// entity handle is refused the same way by both emit calls.
#[test]
fn a_stale_target_keeps_its_own_bits() {
    let (mut world, rows) = world();
    let mut host = LuaMods::new(1, limits());
    let source = r#"
local gone, reused = regia.find("u_3"), regia.find("u_4")
function on_tick(dt)
  assert(not gone:alive() and not reused:alive())
  regia.emit("gone", gone, gone)
  regia.emit_vec3("gone", 1, 2, 3, gone)
  regia.emit("reused", reused, reused)
  regia.emit_vec3("reused", 1, 2, 3, reused)
  for _, bad in ipairs({regia.vec3(1, 2, 3), {gone}, "u_3", true, 5}) do
    for _, send in ipairs({
      function() regia.emit("bad", 1, bad) end,
      function() regia.emit_vec3("bad", 1, 2, 3, bad) end,
    }) do
      local ok, e = pcall(send)
      assert(not ok and tostring(e):find("the target must be an entity", 1, true), tostring(e))
    end
  end
  -- A host userdata that is not an entity cannot leave the mod at all.
  local index = regia.shared_index()
  assert(not pcall(regia.emit, "bad", 1, index))
  assert(not pcall(regia.emit_vec3, "bad", 1, 2, 3, index))
end
"#;
    host.load(files("stale", false, source), &mut world)
        .expect("the mod loads");
    let (gone, reused) = (rows[3], rows[4]);
    world.entities.remove(&gone);
    let entity = world.entities.remove(&reused).expect("u_4 exists");
    // The same index with the next generation: the slot's new occupant.
    let successor = (reused & 0xffff_ffff) | (((reused >> 32) + 1) << 32);
    world.entities.insert(successor, entity);
    host.call_tick(&mut world, 1.0 / 60.0);
    let module = host.get("stale").expect("loaded");
    assert_eq!(
        module.status(),
        &ModStatus::Active,
        "{:?}",
        module.errors().last()
    );
    let events = host.drain_emitted();
    assert_eq!(events.len(), 4);
    for (event, bits) in events.iter().zip([gone, gone, reused, reused]) {
        assert_eq!(event.target, Some(bits), "{}", event.name);
        match &event.value {
            ScriptValue::Entity(value) => assert_eq!(*value, bits, "{}", event.name),
            other => assert_eq!(other, &ScriptValue::Vec3([1.0, 2.0, 3.0]), "{}", event.name),
        }
    }
    assert!(events.iter().all(|e| e.target != Some(successor)));
}

/// `regia.emit_vec3` reads a missing or nil component as 0, as `regia.vec3` does.
#[test]
fn emit_vec3_reads_missing_components_as_vec3_does() {
    let mut host = LuaMods::new(1, limits());
    let source = r#"
function on_tick(dt)
  regia.emit("a", regia.vec3(1))
  regia.emit_vec3("a", 1)
  regia.emit("b", regia.vec3(nil, 2, nil))
  regia.emit_vec3("b", nil, 2, nil)
  regia.emit("c", regia.vec3())
  regia.emit_vec3("c")
  for _, send in ipairs({
    function() regia.vec3("x", 0, 0) end,
    function() regia.emit_vec3("d", "x", 0, 0) end,
  }) do
    assert(not pcall(send))
  end
end
"#;
    host.load(files("short", false, source), &mut NoWorld)
        .expect("the mod loads");
    host.call_tick(&mut NoWorld, 1.0 / 60.0);
    let module = host.get("short").expect("loaded");
    assert_eq!(
        module.status(),
        &ModStatus::Active,
        "{:?}",
        module.errors().last()
    );
    let events = host.drain_emitted();
    assert_eq!(events.len(), 6);
    for pair in events.chunks(2) {
        assert_eq!(pair[0].name, pair[1].name);
        assert_eq!(pair[0].value, pair[1].value, "{}", pair[0].name);
        assert_eq!(pair[1].target, None);
    }
    assert_eq!(events[2].value, ScriptValue::Vec3([0.0, 2.0, 0.0]));
}
