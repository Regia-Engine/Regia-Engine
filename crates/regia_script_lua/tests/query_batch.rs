// SPDX-License-Identifier: MPL-2.0
//! `regia.spatial_index` and `regia.query_batch` (ADR-16097): a batch answers every query the way
//! one query alone answers it, and the answers do not depend on the worker count.

use regia_phys_core::SerialExecutor;
use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_phys_core::spatial::{DetSpatial, SpatialRow};
use regia_phys_core::spatial_batch::{SpatialBatch, SpatialQuery};
use regia_script_lua::{LuaLimits, LuaMods, ModFiles, ModStatus, NoWorld, QueryCounters, ScriptValue};

/// Rows of the test index.
const ROWS: usize = 300;
/// Point queries of the test (`at`).
const POINTS: usize = 200;
/// Every row whose 0-based index is a multiple of this has no position.
const HOLE: usize = 17;
/// Grid cell edge of both indexes.
const CELL: f32 = 12.0;

fn files(id: &str, main: &str) -> ModFiles {
    ModFiles::from_map([
        (
            "luamod.ron".to_owned(),
            format!(
                r#"(format_version: 1, id: "{id}", name: "{id}", version: "1.0.0", entry: "main.lua", api_version: 1)"#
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

/// A fixed sequence of whole numbers from `-range` to `range`: whole coordinates keep every
/// distance exact in `f32` and in Lua's doubles.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, range: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % (2 * range as u64 + 1)) as i64 - range
    }
}

/// The test's rows and queries, as numbers for Rust and as Lua literals for the script.
struct Scene {
    /// `None`: the row has no position.
    rows: Vec<Option<[f32; 3]>>,
    masks: Vec<u64>,
    /// Per-row nearest query masks; `None` uses the shared mask.
    query_masks: Vec<Option<u64>>,
    points: Vec<[f32; 2]>,
    dirs: Vec<[f32; 2]>,
    targets: Vec<[f32; 2]>,
}

const SHARED_MASK: u64 = 0b1110;

fn scene() -> Scene {
    let mut rng = Lcg(7);
    let rows = (0..ROWS)
        .map(|i| {
            let p = [rng.next(100) as f32, (i % 7) as f32, rng.next(100) as f32];
            (i % HOLE != 0).then_some(p)
        })
        .collect();
    let masks = (0..ROWS).map(|i| 1 << (i % 4)).collect();
    let query_masks = (0..ROWS)
        .map(|i| (i % 3 != 0).then_some(if i % 2 == 0 { 0b0101 } else { 0b1000 }))
        .collect();
    let points = (0..POINTS)
        .map(|_| [rng.next(110) as f32, rng.next(110) as f32])
        .collect();
    let axes = [[1.0, 0.0], [0.0, 1.0], [-1.0, 0.0], [0.0, -1.0], [3.0, 4.0]];
    let dirs = (0..ROWS).map(|i| axes[i % axes.len()]).collect();
    let targets = (0..ROWS)
        .map(|_| [rng.next(100) as f32, rng.next(100) as f32])
        .collect();
    Scene {
        rows,
        masks,
        query_masks,
        points,
        dirs,
        targets,
    }
}

fn lua_list<T>(items: &[T], f: impl Fn(&T) -> String) -> String {
    let parts: Vec<String> = items.iter().map(f).collect();
    format!("{{{}}}", parts.join(", "))
}

/// The script: one index, five batches, each answer emitted as `out|rows|measures`.
fn script(scene: &Scene) -> String {
    let xyz = lua_list(&scene.rows, |r| match r {
        Some(p) => format!("{}, {}, {}", p[0], p[1], p[2]),
        None => "nil, nil, nil".to_owned(),
    });
    let masks = lua_list(&scene.masks, u64::to_string);
    let qmask = lua_list(&scene.query_masks, |m| {
        m.map_or("nil".to_owned(), |m| m.to_string())
    });
    let points = lua_list(&scene.points, |p| format!("{}, {}", p[0], p[1]));
    let dirs = lua_list(&scene.dirs, |d| format!("{}, {}", d[0], d[1]));
    let targets = lua_list(&scene.targets, |t| format!("{}, {}", t[0], t[1]));
    format!(
        r#"
local XYZ, MASKS, QMASK = {xyz}, {masks}, {qmask}
local POINTS, DIRS, TO = {points}, {dirs}, {targets}
local ROWS, SHARED = {ROWS}, {SHARED_MASK}
local index = regia.spatial_index({{cell = {CELL}}})
local from = {{}}
for i = 1, ROWS do from[i] = i end
local out, rows, measures = {{}}, {{}}, {{}}
local specs = {{
  nearest = {{kind = "nearest", from = from, radius = 40, mask = SHARED, masks = QMASK}},
  within = {{kind = "within", at = POINTS, radius = 25}},
  sector = {{kind = "sector", from = from, dirs = DIRS, cos_half = 0.5, radius = 50}},
  line = {{kind = "line", from = from, to = TO, radius = 1.5}},
  far = {{kind = "nearest", at = POINTS, radius = 1000000}},
}}
local order = {{"nearest", "within", "sector", "line", "far"}}
function on_tick(dt)
  assert(index:build(ROWS, XYZ, MASKS) == ROWS and index:count() == ROWS)
  for _, name in ipairs(order) do
    local spec = specs[name]
    spec.rows, spec.measures = rows, measures
    local again, total = regia.query_batch(index, spec, out)
    assert(again == out)
    regia.emit(name, table.concat(out, ",") .. "|" .. table.concat(rows, ",") .. "|" ..
      table.concat(measures, ",") .. "|" .. total)
  end
end
"#
    )
}

/// What one query alone answers: `(out, rows, measures, total)` in the script's layout.
fn reference(scene: &Scene, name: &str) -> (Vec<f64>, Vec<f64>, Vec<f32>, f64) {
    let rows: Vec<SpatialRow> = scene
        .rows
        .iter()
        .enumerate()
        .map(|(slot, r)| SpatialRow {
            slot,
            body: BroadBody::new(r.unwrap_or([0.0; 3]), 0.0, [0.0, 0.0]),
            group_mask: if r.is_some() { scene.masks[slot] } else { 0 },
            flags: 0,
        })
        .collect();
    let mut index = DetSpatial::new(BroadphaseConfig {
        cell_size: CELL,
        floor_rule: FloorRule::Never,
        ..BroadphaseConfig::default()
    });
    index.build(&rows).expect("slots are a permutation");
    let point = |p: [f32; 3]| BroadBody::new(p, 0.0, [0.0, 0.0]);
    let from_row = |slot: usize, mask: u64| {
        let mask = if scene.rows[slot].is_some() { mask } else { 0 };
        (point(rows[slot].body.pos), mask)
    };
    let queries: Vec<SpatialQuery> = match name {
        "nearest" => (0..ROWS)
            .map(|q| {
                let (p, m) = from_row(q, scene.query_masks[q].unwrap_or(SHARED_MASK));
                SpatialQuery::nearest(p, 40.0, m).excluding(q)
            })
            .collect(),
        "within" => scene
            .points
            .iter()
            .map(|p| SpatialQuery::within(point([p[0], 0.0, p[1]]), 25.0, u64::MAX))
            .collect(),
        "sector" => (0..ROWS)
            .map(|q| {
                let (p, m) = from_row(q, u64::MAX);
                SpatialQuery::sector(p, scene.dirs[q], 0.5, 50.0, m).excluding(q)
            })
            .collect(),
        "line" => (0..ROWS)
            .map(|q| {
                let (p, m) = from_row(q, u64::MAX);
                SpatialQuery::segment_first(p, scene.targets[q], 1.5, m).excluding(q)
            })
            .collect(),
        "far" => scene
            .points
            .iter()
            .map(|p| SpatialQuery::nearest(point([p[0], 0.0, p[1]]), 1_000_000.0, u64::MAX))
            .collect(),
        other => panic!("no reference for {other}"),
    };
    let single = matches!(name, "nearest" | "line" | "far");
    let (mut out, mut hit_rows, mut measures, mut total) = (Vec::new(), Vec::new(), Vec::new(), 0.0);
    let mut batch = SpatialBatch::new();
    for query in queries {
        batch.clear();
        batch.push(query);
        batch.run(&index, &SerialExecutor);
        if single {
            let hit = batch.first(0);
            out.push(hit.map_or(0.0, |h| (h.slot + 1) as f64));
            measures.push(hit.map_or(0.0, |h| h.measure));
            total += f64::from(u8::from(hit.is_some()));
        } else {
            let hits = batch.hits(0);
            out.push(hits.len() as f64);
            total += hits.len() as f64;
            for hit in hits {
                hit_rows.push((hit.slot + 1) as f64);
                measures.push(hit.measure);
            }
        }
    }
    (out, hit_rows, measures, total)
}

fn numbers(part: &str) -> Vec<f64> {
    if part.is_empty() {
        return Vec::new();
    }
    part.split(',').map(|n| n.parse().expect("a number")).collect()
}

/// Runs the script for `ticks` ticks with `workers` query workers; returns the last tick's
/// answers by name and the mod's counters.
fn run(scene: &Scene, workers: usize, ticks: usize) -> (Vec<(String, String)>, QueryCounters) {
    let mut host = LuaMods::new(1, limits());
    host.load(files("q", &script(scene)), &mut NoWorld)
        .expect("the mod loads");
    host.set_query_workers(workers);
    let mut answers = Vec::new();
    for _ in 0..ticks {
        host.call_tick(&mut NoWorld, 1.0 / 60.0);
        answers = host
            .drain_emitted()
            .into_iter()
            .map(|e| match e.value {
                ScriptValue::String(s) => (e.name, s),
                other => panic!("{} sent {other:?}", e.name),
            })
            .collect();
    }
    let module = host.get("q").expect("loaded");
    assert_eq!(
        module.status(),
        &ModStatus::Active,
        "{:?}",
        module.errors().last()
    );
    (answers, module.query_counters())
}

#[test]
fn a_batch_answers_each_query_as_one_query_alone_does() {
    let scene = scene();
    // The second tick reuses the index, the batch and the output tables.
    let (answers, counters) = run(&scene, 1, 2);
    assert_eq!(answers.len(), 5);
    for (name, answer) in &answers {
        let parts: Vec<&str> = answer.split('|').collect();
        assert_eq!(parts.len(), 4, "{name}: {answer}");
        let (out, rows, measures, total) = reference(&scene, name);
        assert_eq!(numbers(parts[0]), out, "{name}: answers");
        assert_eq!(numbers(parts[1]), rows, "{name}: hit rows");
        let got: Vec<f32> = numbers(parts[2]).into_iter().map(|m| m as f32).collect();
        assert_eq!(got, measures, "{name}: measures");
        assert_eq!(numbers(parts[3]), vec![total], "{name}: total");
        assert!(total > 0.0, "{name} finds something");
    }
    assert_eq!(counters.builds, 2);
    assert_eq!(counters.rows, ROWS as u64);
    assert_eq!(counters.calls, 10);
    assert_eq!(counters.queries, 2 * (3 * ROWS + 2 * POINTS) as u64);
    assert_eq!(counters.workers, 1);
}

#[test]
fn the_answers_do_not_depend_on_the_worker_count() {
    let scene = scene();
    let (serial, serial_counters) = run(&scene, 1, 3);
    for workers in [2, 4, 8] {
        let (answers, counters) = run(&scene, workers, 3);
        assert_eq!(answers, serial, "{workers} workers");
        assert_eq!(
            (
                counters.builds,
                counters.rows,
                counters.calls,
                counters.queries,
                counters.hits
            ),
            (
                serial_counters.builds,
                serial_counters.rows,
                serial_counters.calls,
                serial_counters.queries,
                serial_counters.hits
            ),
            "{workers} workers"
        );
    }
}

#[test]
fn bad_specs_are_refused_with_lua_bad_value() {
    let source = r#"
local index = regia.spatial_index()
local function refused(spec, needle)
  local ok, e = pcall(regia.query_batch, index, spec)
  assert(not ok, needle)
  assert(tostring(e):find(needle, 1, true), tostring(e))
end
refused({kind = "nearest", from = {1}, radius = 1}, "no rows yet")
assert(index:build(3, {0, 0, 0, 5, 0, 0, nil, nil, nil}) == 3)
refused({kind = "closest", from = {1}, radius = 1}, "`kind`")
refused({kind = "nearest", from = {1}}, "needs a `radius`")
refused({kind = "nearest", radius = 1}, "exactly one of")
refused({kind = "nearest", from = {1}, at = {0, 0}, radius = 1}, "exactly one of")
refused({kind = "within", at = {0, 0, 0}, radius = 1}, "must be even")
refused({kind = "nearest", from = {4}, radius = 1}, "from 1 to 3")
refused({kind = "nearest", from = {1.5}, radius = 1}, "from 1 to 3")
refused({kind = "nearest", from = {1}, radius = -1}, "0 or more")
refused({kind = "nearest", from = {1}, radius = 1, mask = -1}, "2^53 - 1")
refused({kind = "sector", from = {1}, radius = 1, cos_half = 0}, "`dirs`")
refused({kind = "line", from = {1}}, "`to`")
local many = {}
for i = 1, 4097 do many[i] = 1 end
refused({kind = "nearest", from = many, radius = 1}, "at most 4096")
assert(not pcall(index.build, index, 1.5, {}))
assert(not pcall(index.build, index, 1, {0 / 0, 0, 0}))
-- A refused build leaves the index without rows until the next good one.
refused({kind = "nearest", from = {1}, radius = 1}, "no rows yet")
assert(index:build(3, {0, 0, 0, 5, 0, 0, nil, nil, nil}) == 3)
assert(not pcall(regia.spatial_index, {cell = 0}))
assert(not pcall(regia.query_batch, {}, {kind = "nearest", from = {1}, radius = 1}))
-- The row without a position neither asks nor answers.
local out = regia.query_batch(index, {kind = "nearest", from = {1, 3}, radius = 100})
assert(out[1] == 2 and out[2] == 0, tostring(out[1]) .. " " .. tostring(out[2]))
-- A shorter answer clears the tail of the longer one before it.
local counts = regia.query_batch(index, {kind = "within", at = {0, 0, 5, 0, 9, 9}, radius = 1})
assert(#counts == 3)
regia.query_batch(index, {kind = "within", at = {0, 0}, radius = 1}, counts)
assert(#counts == 1 and counts[1] == 1)
regia.query_batch(index, {kind = "nearest", from = {1}, radius = 1, flag = true})
"#;
    let mut host = LuaMods::new(1, limits());
    host.load(files("bad", source), &mut NoWorld)
        .expect("the checks pass");

    let err = host
        .load(
            files(
                "unbuilt",
                "regia.query_batch(regia.spatial_index(), {kind = 'within', at = {}, radius = 1})",
            ),
            &mut NoWorld,
        )
        .expect_err("an unbuilt index is refused");
    assert_eq!(err.code.code(), "lua_bad_value");
}

/// 300 rows on one spot: every row is within reach of every other, 89 700 hits in all.
const CROWD: &str = r#"
local n, xyz, from = 300, {}, {}
for i = 1, n do xyz[3 * i - 2], xyz[3 * i - 1], xyz[3 * i] = 0, 0, 0; from[i] = i end
local index = regia.spatial_index()
index:build(n, xyz)
"#;

#[test]
fn an_answer_too_long_to_list_is_refused_before_it_is_stored() {
    let source = format!(
        "{CROWD}
local counts, total = regia.query_batch(index, {{kind = 'within', from = from, radius = 1}})
assert(total == 89700 and counts[1] == 299, tostring(total))
local rows = {{}}
local ok, e = pcall(regia.query_batch, index, {{kind = 'within', from = from, radius = 1, rows = rows}})
assert(not ok and tostring(e):find('at most 65536 hits', 1, true), tostring(e))
assert(#rows == 0, 'nothing is stored')
"
    );
    let mut host = LuaMods::new(1, limits());
    host.load(files("crowd", &source), &mut NoWorld)
        .expect("the long answer is counted, not listed");
}

#[test]
fn answers_stored_past_the_memory_cap_fail_the_call_as_a_memory_error() {
    // About 60 000 listed hits need well over a MiB of table; the mod may hold 512 KiB.
    let source = format!(
        "{CROWD}
local from = {{}}
for i = 1, 200 do from[i] = i end
regia.query_batch(index, {{kind = 'within', from = from, radius = 1, rows = {{}}, measures = {{}}}})
"
    );
    let mut host = LuaMods::new(
        1,
        LuaLimits {
            memory_limit_bytes: 512 * 1024,
            ..limits()
        },
    );
    let err = host
        .load(files("heavy", &source), &mut NoWorld)
        .expect_err("the answers do not fit the cap");
    assert_eq!(err.code.code(), "lua_memory", "{}", err.message);
}
