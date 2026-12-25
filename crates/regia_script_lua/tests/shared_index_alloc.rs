// SPDX-License-Identifier: MPL-2.0
//! A warm shared snapshot allocates nothing (ADR-16193): the host rebuilds the snapshot every
//! tick, and a tick that asks the shared index every kind of batch, every group sum and every row
//! position 33 times allocates exactly what a tick that asks once allocates.
//!
//! One test in this binary, so nothing else allocates while it measures.

#[expect(dead_code, reason = "this file builds its own manifest and host")]
mod common;

use common::TestWorld;
use regia_core::math::Vec3;
use regia_script_lua::{LuaLimits, LuaMods, ModFiles, ModStatus, SharedRows};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

// The shared counting allocator (ADR-3291).
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Units in the world and in the shared rows.
const N: usize = 400;

/// Odd ticks ask once, even ticks 33 times; the queries are the same every time, so every
/// answer has the same length.
const SOURCE: &str = r#"
local N = 400
local from, at, dirs = {}, {}, {}
for i = 1, N do
  from[i] = i
  at[2 * i - 1], at[2 * i] = (i * 11) % 200 - 100, (i * 29) % 200 - 100
  dirs[2 * i - 1], dirs[2 * i] = 1, 0
end
local index = regia.shared_index()
local out, rows, measures = {}, {}, {}
local specs = {
  {kind = "nearest", from = from, radius = 1000000, mask = 255, measures = measures},
  {kind = "within", at = at, radius = 25, rows = rows, measures = measures},
  {kind = "sector", from = from, dirs = dirs, cos_half = 0.5, radius = 40, rows = rows},
}
local tick, acc = 0, 0
function on_tick(dt)
  tick = tick + 1
  local reps = tick % 2 == 1 and 1 or 33
  for _ = 1, reps do
    for k = 1, #specs do regia.query_batch(index, specs[k], out) end
    for bit = 0, 7 do
      local x, y, z, n = index:group_sum(bit)
      acc = acc + x + n
    end
    for row = 1, N, 7 do
      local x = index:position(row)
      if x then acc = acc + x end
    end
  end
end
"#;

#[test]
fn a_warm_shared_snapshot_allocates_nothing() {
    let manifest =
        r#"(format_version: 1, id: "s", name: "s", version: "1.0.0", entry: "main.lua", api_version: 1)"#;
    let files = ModFiles::from_map([
        ("luamod.ron".to_owned(), manifest.to_owned()),
        ("main.lua".to_owned(), SOURCE.to_owned()),
    ]);
    let mut world = TestWorld::default();
    let entities = (0..N)
        .map(|i| {
            let p = Vec3::new(
                ((i * 37) % 200) as f32 - 100.0,
                0.0,
                ((i * 53) % 200) as f32 - 100.0,
            );
            world.add(&format!("u_{i}"), p)
        })
        .collect::<Vec<_>>();
    let masks = (0..N).map(|i| 1u64 << (i % 8)).collect();
    let mut host = LuaMods::new(
        1,
        LuaLimits {
            // A loaded test machine must not trip the wall-clock watchdog.
            max_call_millis: 600_000,
            ..LuaLimits::default()
        },
    );
    host.set_shared_rows(Some(SharedRows::new(entities).with_masks(masks)))
        .expect("the rows are valid");
    host.load(files, &mut world).expect("the mod loads");
    // One worker: the pool's task spawns are not the call's own allocations.
    host.set_query_workers(1);
    for _ in 0..6 {
        host.call_tick(&mut world, 1.0 / 60.0);
    }
    let ((), once) = alloc_counter::measure(|| host.call_tick(&mut world, 1.0 / 60.0));
    let ((), many) = alloc_counter::measure(|| host.call_tick(&mut world, 1.0 / 60.0));
    let module = host.get("s").expect("loaded");
    assert_eq!(
        module.status(),
        &ModStatus::Active,
        "{:?}",
        module.errors().last()
    );
    assert_eq!(host.shared_stats().builds, 8);
    assert_eq!(host.shared_stats().placed, N as u64);
    assert_eq!(
        many.allocs,
        once.allocs,
        "32 more rounds of batches, group sums and positions allocated {} times ({} bytes)",
        many.allocs.saturating_sub(once.allocs),
        many.bytes.saturating_sub(once.bytes)
    );
}
