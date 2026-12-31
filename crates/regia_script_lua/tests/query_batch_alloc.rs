// SPDX-License-Identifier: MPL-2.0
//! A warm `index:build` and `regia.query_batch` allocate nothing (ADR-16097): a tick that rebuilds
//! the index and asks every kind of batch 33 times allocates exactly what a tick that does it once
//! allocates.
//!
//! One test in this binary, so nothing else allocates while it measures.

use regia_script_lua::{LuaLimits, LuaMods, ModFiles, ModStatus, NoWorld};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

// The shared counting allocator (ADR-3291).
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Odd ticks run the batches once, even ticks 33 times; the queries come from the same rows and
/// points every time, so every answer has the same length.
const SOURCE: &str = r#"
local N = 400
local xyz, masks, from, at, dirs, to = {}, {}, {}, {}, {}, {}
for i = 1, N do
  xyz[3 * i - 2], xyz[3 * i - 1], xyz[3 * i] = (i * 37) % 200 - 100, 0, (i * 53) % 200 - 100
  masks[i] = 2 ^ (i % 8)
  from[i] = i
  at[2 * i - 1], at[2 * i] = (i * 11) % 200 - 100, (i * 29) % 200 - 100
  dirs[2 * i - 1], dirs[2 * i] = 1, 0
  to[2 * i - 1], to[2 * i] = (i * 13) % 200 - 100, (i * 7) % 200 - 100
end
local index = regia.spatial_index({cell = 32})
local out, rows, measures = {}, {}, {}
local specs = {
  {kind = "nearest", from = from, radius = 1000000, mask = 255, measures = measures},
  {kind = "within", at = at, radius = 25, rows = rows, measures = measures},
  {kind = "sector", from = from, dirs = dirs, cos_half = 0.5, radius = 40, rows = rows},
  {kind = "line", from = from, to = to, radius = 1},
}
local tick = 0
function on_tick(dt)
  tick = tick + 1
  local reps = tick % 2 == 1 and 1 or 33
  for _ = 1, reps do
    index:build(N, xyz, masks)
    for k = 1, #specs do regia.query_batch(index, specs[k], out) end
  end
end
"#;

#[test]
fn a_warm_query_batch_allocates_nothing() {
    let manifest =
        r#"(format_version: 1, id: "q", name: "q", version: "1.0.0", entry: "main.lua", api_version: 1)"#;
    let files = ModFiles::from_map([
        ("luamod.ron".to_owned(), manifest.to_owned()),
        ("main.lua".to_owned(), SOURCE.to_owned()),
    ]);
    let mut host = LuaMods::new(
        1,
        LuaLimits {
            // A loaded test machine must not trip the wall-clock watchdog.
            max_call_millis: 600_000,
            ..LuaLimits::default()
        },
    );
    host.load(files, &mut NoWorld).expect("the mod loads");
    // One worker: the pool's task spawns are not the call's own allocations.
    host.set_query_workers(1);
    for _ in 0..6 {
        host.call_tick(&mut NoWorld, 1.0 / 60.0);
    }
    let ((), once) = alloc_counter::measure(|| host.call_tick(&mut NoWorld, 1.0 / 60.0));
    let ((), many) = alloc_counter::measure(|| host.call_tick(&mut NoWorld, 1.0 / 60.0));
    let module = host.get("q").expect("loaded");
    assert_eq!(
        module.status(),
        &ModStatus::Active,
        "{:?}",
        module.errors().last()
    );
    assert_eq!(module.query_counters().calls, 4 * (4 + 4 * 33));
    assert_eq!(
        many.allocs,
        once.allocs,
        "32 more builds and 128 more batches allocated {} times ({} bytes)",
        many.allocs.saturating_sub(once.allocs),
        many.bytes.saturating_sub(once.bytes)
    );
}
