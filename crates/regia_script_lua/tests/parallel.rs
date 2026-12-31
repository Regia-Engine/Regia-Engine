// SPDX-License-Identifier: MPL-2.0
//! Mods that tick in parallel (ADR-16075): the outcome of a tick does not depend on the number of
//! threads, and equals a serial tick for mods that do not read each other's writes.

#[expect(dead_code, reason = "this file builds its own manifests and host")]
mod common;

use common::TestWorld;
use regia_core::math::Vec3;
use regia_script_lua::{LuaErrorCode, LuaLimits, LuaMods, ModFiles, ModStatus, NoWorld, ScriptValue};

const WORKERS: [usize; 5] = [1, 2, 4, 8, 14];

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
        ..LuaLimits::default()
    }
}

fn host(mods: &[ModFiles], world: &mut TestWorld) -> LuaMods {
    let mut host = LuaMods::new(1234, limits());
    for files in mods {
        host.load(files.clone(), world).expect("the mod loads");
    }
    host
}

/// Everything a tick leaves behind: the world, every mod's status, counters and globals, and the
/// events the host drains.
fn outcome(host: &mut LuaMods, world: &TestWorld) -> String {
    let events = format!("{:?}", host.drain_emitted());
    let mods: Vec<String> = host
        .iter()
        .map(|m| {
            let globals = host.globals(m.id(), None, 1000).expect("the mod exists");
            let plain: Vec<_> = globals
                .iter()
                .filter(|g| g.kind != "table" && g.kind != "function")
                .collect();
            let used = m.counters();
            // The bytes a state holds are left out: a parallel tick keeps its own handle cache entries.
            format!(
                "{} {:?} {} {} {plain:?}",
                m.id(),
                m.status(),
                used.calls,
                used.peak_instructions
            )
        })
        .collect();
    format!("{world:?}\n{events}\n{}", mods.join("\n"))
}

fn run(mods: &[ModFiles], parallel: bool, workers: usize, ticks: usize) -> String {
    let mut world = TestWorld::default();
    for k in 1..=8 {
        world.add(
            &format!("mark{k}"),
            Vec3::new(k as f32 * 12.0, 0.0, k as f32 * 9.0),
        );
    }
    let mut host = host(mods, &mut world);
    host.set_parallel_ticks(parallel);
    host.set_tick_workers(workers);
    for _ in 0..ticks {
        host.call_tick(&mut world, 1.0 / 60.0);
    }
    outcome(&mut host, &world)
}

/// Moves, spawns, despawns, component edits, random numbers and events, on the mod's own entities.
const BUSY: &str = r#"
regia.component("stat", { props = { hp = { type = "number", default = 5 }, boss = { type = "entity" } } })
local units, tick = {}, 0
total, seen = 0, 0
function on_start()
  for i = 1, 6 do units[i] = regia.spawn("unit", regia.vec3(i, 0, 0)) end
end
function on_tick(dt)
  tick = tick + 1
  local goal = regia.find("mark" .. math.random(1, 8)):position()
  for i, unit in ipairs(units) do
    unit:set_position(unit:position() + (goal - unit:position()) * dt)
    total = total + unit:position():length()
  end
  local fresh = regia.spawn("unit", regia.vec3(math.random(), tick, 0))
  fresh:add("stat")
  fresh:set_prop("stat", "hp", tick)
  fresh:set_prop("stat", "boss", units[1])
  units[1]:despawn()
  table.remove(units, 1)
  units[#units + 1] = fresh
  seen = seen + fresh:props("stat").hp
  regia.emit("tick", { n = tick, unit = fresh })
end
"#;

#[test]
fn a_parallel_tick_equals_a_serial_one_at_any_worker_count() {
    // Entity names differ per mod, because mods that look up one shared name would read each other's
    // writes in a serial tick. Component names differ because each one belongs to a single mod.
    let mods: Vec<ModFiles> = (0..14)
        .map(|n| {
            files(
                &format!("mod{n:02}"),
                n != 5,
                &BUSY
                    .replace("\"unit\"", &format!("\"unit{n}\""))
                    .replace("\"stat\"", &format!("\"stat{n}\"")),
            )
        })
        .collect();
    let serial = run(&mods, false, 0, 40);
    assert!(
        serial.contains("Active") && !serial.contains("Disabled"),
        "{serial}"
    );
    for workers in WORKERS {
        assert_eq!(run(&mods, true, workers, 40), serial, "{workers} workers");
    }
}

#[test]
fn mods_that_touch_the_same_entities_still_agree_at_any_worker_count() {
    let source = r#"
        function on_tick(dt)
          local mark = regia.find("mark1")
          mark:set_position(mark:position() + regia.vec3(math.random(), 1, 0))
        end"#;
    let mods: Vec<ModFiles> = (0..9).map(|n| files(&format!("mod{n}"), true, source)).collect();
    let one = run(&mods, true, 1, 20);
    for workers in WORKERS {
        assert_eq!(run(&mods, true, workers, 20), one, "{workers} workers");
    }
    // Every mod started from the same position, so the last one's single step is what stays.
    let mut world = TestWorld::default();
    world.add("mark1", Vec3::ZERO);
    let mut host = host(&mods, &mut world);
    host.call_tick(&mut world, 1.0);
    assert_eq!(world.position_of("mark1").map(|p| p.y), Some(1.0));
    host.set_parallel_ticks(false);
    host.call_tick(&mut world, 1.0);
    assert_eq!(world.position_of("mark1").map(|p| p.y), Some(10.0));
}

#[test]
fn serial_mods_run_before_and_after_a_group() {
    let write =
        |x: u32| format!("function on_tick() regia.find('m'):set_position(regia.vec3({x}, 0, 0)) end");
    let read = "saw = -1 function on_tick() saw = regia.find('m'):position().x end";
    let mut world = TestWorld::default();
    world.add("m", Vec3::ZERO);
    let mut host = host(
        &[
            files("a", false, &write(1)),
            files("b", true, read),
            files("c", true, &write(2)),
            files("d", true, read),
            files("e", false, read),
        ],
        &mut world,
    );
    host.set_tick_workers(3);
    host.call_tick(&mut world, 1.0);
    let saw = |id: &str| {
        host.globals(id, None, 100)
            .expect("loaded")
            .into_iter()
            .find(|g| g.key == "saw")
            .and_then(|g| g.value)
    };
    assert_eq!(
        saw("b"),
        Some(ScriptValue::Number(1.0)),
        "the serial mod before the group"
    );
    assert_eq!(
        saw("d"),
        Some(ScriptValue::Number(1.0)),
        "not its neighbour's write"
    );
    assert_eq!(saw("e"), Some(ScriptValue::Number(2.0)), "the group's writes");
    let times = host.tick_times();
    assert_eq!(
        (times.parallel_groups, times.parallel_mods, times.workers),
        (1, 3, 3)
    );
}

#[test]
fn a_mod_reads_its_own_pending_writes() {
    let source = r#"
        regia.component("tag", { props = { n = { type = "number", default = 1 } } })
        ok = false
        function on_tick()
          local mark = regia.find("mark")
          mark:set_position(regia.vec3(4, 5, 6))
          assert(mark:position() == regia.vec3(4, 5, 6))
          local e = regia.spawn("fresh", regia.vec3(1, 0, 0))
          assert(e:alive() and e:name() == "fresh" and e:position().x == 1)
          assert(regia.find("fresh") == e)
          assert(e:add("tag") and not e:add("tag") and e:has("tag"))
          e:set_prop("tag", "n", 7)
          assert(e:props("tag").n == 7)
          assert(e:remove("tag") and not e:has("tag"))
          assert(not pcall(function() return e:id() end))
          assert(e:despawn() and not e:alive() and e:position() == nil)
          assert(regia.find("fresh") == nil)
          assert(not mark:despawn())
          ok = true
        end"#;
    let mut world = TestWorld::default();
    world.add("mark", Vec3::ZERO);
    let mut host = host(&[files("a", true, source)], &mut world);
    host.call_tick(&mut world, 1.0);
    let module = host.get("a").expect("loaded");
    assert_eq!(module.status(), &ModStatus::Active);
    assert_eq!(world.names(), ["mark"]);
    assert_eq!(world.position_of("mark"), Some(Vec3::new(4.0, 5.0, 6.0)));
}

#[test]
fn a_handle_spawned_in_a_parallel_tick_names_the_entity_afterwards() {
    let source = r#"
        local e, by_key = nil, {}
        same = false
        function on_tick()
          if not e then
            e = regia.spawn("late", regia.vec3(0, 0, 0))
            by_key[e] = true
          else
            e:set_position(e:position() + regia.vec3(1, 0, 0))
            same = regia.find("late") == e and by_key[regia.find("late")] == true and e:id() ~= nil
          end
        end"#;
    let mut world = TestWorld::default();
    let mods = [
        files("a", true, source),
        files("b", true, &source.replace("late", "other")),
    ];
    let mut host = host(&mods, &mut world);
    for _ in 0..3 {
        host.call_tick(&mut world, 1.0);
    }
    assert_eq!(world.position_of("late"), Some(Vec3::new(2.0, 0.0, 0.0)));
    assert_eq!(world.position_of("other"), Some(Vec3::new(2.0, 0.0, 0.0)));
    for id in ["a", "b"] {
        let globals = host.globals(id, None, 100).expect("loaded");
        let same = globals
            .iter()
            .find(|g| g.key == "same")
            .and_then(|g| g.value.clone());
        assert_eq!(same, Some(ScriptValue::Bool(true)), "{id}");
    }
}

#[test]
fn limits_hold_for_each_mod_and_spare_its_neighbours() {
    let count = "n = 0 function on_tick() n = n + 1 end";
    let mods = [
        files("a", true, count),
        files(
            "budget",
            true,
            "function on_tick() regia.spawn('kept', regia.vec3(0, 0, 0)) while true do end end",
        ),
        files(
            "memory",
            true,
            "function on_tick() local t = {} for i = 1, 1e9 do t[i] = { i } end end",
        ),
        files("raise", true, "function on_tick() error('no') end"),
        files("z", true, count),
    ];
    for workers in WORKERS {
        let mut world = TestWorld::default();
        let mut host = host(&mods, &mut world);
        host.set_tick_workers(workers);
        for _ in 0..3 {
            host.call_tick(&mut world, 1.0);
        }
        let code = |id: &str| match host.get(id).expect("loaded").status() {
            ModStatus::Active => None,
            ModStatus::Disabled { code, .. } => Some(*code),
        };
        assert_eq!(code("a"), None);
        assert_eq!(code("z"), None);
        assert_eq!(code("budget"), Some(LuaErrorCode::InstructionBudget));
        assert!(
            matches!(
                code("memory"),
                Some(LuaErrorCode::Memory | LuaErrorCode::InstructionBudget)
            ),
            "{:?}",
            code("memory")
        );
        assert_eq!(code("raise"), Some(LuaErrorCode::Runtime));
        // As in a serial tick, what a call wrote before it failed stays.
        assert_eq!(world.names(), ["kept"]);
    }
}

#[test]
fn a_world_without_a_view_ticks_the_mods_one_after_the_other() {
    let mut host = LuaMods::new(1, limits());
    host.load(
        files("a", true, "n = 0 function on_tick() n = n + 1 end"),
        &mut NoWorld,
    )
    .expect("loads");
    host.call_tick(&mut NoWorld, 1.0);
    assert!(host.get("a").expect("loaded").is_active());
    assert_eq!(host.tick_times().parallel_groups, 0);
}

#[test]
fn batch_calls_match_the_single_calls_in_both_modes() {
    let source = r#"
        regia.component("stat", { props = { hp = { type = "number", default = 5, max = 50 } } })
        local units = {}
        ok = false
        function on_start()
          for i = 1, 5 do units[i] = regia.spawn("u" .. i, regia.vec3(i, 0, 0)) end
          for i = 1, 4 do units[i]:add("stat") end
        end
        function on_tick()
          local xyz, found = regia.positions(units)
          assert(found == 5 and #xyz == 15)
          for i = 1, 5 do
            assert(xyz[i * 3 - 2] == units[i]:position().x)
            xyz[i * 3 - 1] = 9
          end
          xyz[1] = nil
          assert(regia.set_positions(units, xyz) == 4)
          assert(units[1]:position().y == 0 and units[2]:position().y == 9)
          local again, n = regia.positions(units, xyz)
          assert(again == xyz and n == 5 and xyz[1] == 1)
          local hp, with = regia.get_props(units, "stat", "hp")
          assert(with == 4 and hp[1] == 5 and hp[5] == nil)
          hp[1], hp[2] = 99, nil
          assert(regia.set_props(units, "stat", "hp", hp) == 3)
          assert(units[1]:props("stat").hp == 50 and units[2]:props("stat").hp == 5)
          assert(not pcall(regia.positions, { 1 }))
          assert(not pcall(regia.positions, "no"))
          assert(not pcall(regia.get_props, units, "stat", "nope"))
          assert(not pcall(regia.set_positions, units, { 0 / 0, 0, 0 }))
          local many = {}
          for i = 1, 4097 do many[i] = units[1] end
          assert(not pcall(regia.positions, many))
          ok = true
          on_tick = function() end
        end"#;
    for parallel in [false, true] {
        let mut world = TestWorld::default();
        let mut host = host(&[files("a", parallel, source)], &mut world);
        host.call_tick(&mut world, 1.0);
        let module = host.get("a").expect("loaded");
        assert_eq!(module.status(), &ModStatus::Active, "parallel {parallel}");
    }
}
