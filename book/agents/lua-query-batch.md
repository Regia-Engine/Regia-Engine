# Batched spatial queries (`regia.query_batch`)

A script that asks "who is nearest to this unit?" for every unit in a loop pays for a scan of every other unit each
time. `regia.spatial_index` and `regia.query_batch` move that work into the engine: the script fills an index from a flat
array of positions, then asks many nearest, radius, sector or line-of-fire questions in one call. The engine answers
them on its compute threads, in a fixed order, and writes the answers into tables the script passes back in. The
decision is ADR-16097; [Parallel mods](lua-parallel-mods.md) has the batch calls that read the positions.

## The index

`index:build` is deprecated (ADR-16193): it keeps working and logs one deprecation line per mod on first use. New mods
read the host's [shared index](#the-shared-index), which the host builds once per tick for every mod.

```lua
local index = regia.spatial_index({ cell = 32 })   -- cell: grid edge in metres, default 16
index:build(count, xyz [, masks [, radius]])         -- returns count
index:count()                                        -- rows of the last build
```

- Row `i` (1 to `count`) is at `xyz[3i-2]`, `xyz[3i-1]`, `xyz[3i]`: the layout `regia.positions` writes. Queries
  measure on the ground plane (x and z); y is kept but does not count.
- A row whose x is `nil` has no position (`regia.positions` leaves `nil` for an entity that is gone). No query finds
  it and a query asked from it finds nothing.
- `masks[i]` is the row's group bits (default 1), a whole number from 0 to 2^53 - 1. A query finds a row when the two
  masks share a bit, so mask 0 is never found.
- `radius` is the rows' own size: one number for every row or a table per row, default 0. A radius query finds a row
  that touches its circle.
- A refused build (a non-finite position, a bad mask or radius) leaves the index without rows: queries are refused
  until the next build succeeds.
- `count` is at most 65,536 (`MAX_INDEX_ROWS`). Rebuild once per tick, after the units moved. The index keeps its
  buffers, so a rebuild of the same size allocates nothing.
- Make an index once and build it again. The indexes a mod keeps hold at most 524,288 rows together: each counts the
  most rows it ever held, and at least 8,192, so a mod can keep 64 small ones or 8 of the largest size.
- The cell size changes speed, not answers. Pick about the radius of the queries you ask most.

## Asking

```lua
local out, total = regia.query_batch(index, spec [, out])
```

`spec` is a table; keep one per kind of question and refill it, so the call makes no garbage.

| Field | Meaning |
|---|---|
| `kind` | `"nearest"`, `"within"` (every row in a radius), `"sector"` (a cone on the ground) or `"line"` (first row a path touches) |
| `from` | Array of row numbers: the query point is that row's position, and the row never finds itself |
| `at` | Instead of `from`: flat `x, z` pairs |
| `radius` | Reach in metres. Required, except for `line`, where it is the path's half-width (default 0, a line of fire) |
| `mask` | Groups to look for, shared by every query (default every group) |
| `masks` | Per query: `masks[q]` replaces `mask` for query `q`; a `nil` entry uses `mask` |
| `dirs` | `sector` only: flat `x, z` direction pairs, one per query (need not be unit length) |
| `cos_half` | `sector` only: cosine of the cone's half angle (0.5 is a 120° cone) |
| `to` | `line` only: flat `x, z` end points, one per query |
| `rows` | Optional table: `within` and `sector` list every hit's row here, query after query |
| `measures` | Optional table: squared distance of each hit (`nearest`, `within`, `sector`), or the fraction of the path to the first contact (`line`). One per query for `nearest` and `line` (0 without a hit), one per hit otherwise |

Exactly one of `from` and `at`; at most 4,096 queries per call (`MAX_BATCH_ENTITIES`).

The answers, in the order of the queries:

- `nearest` and `line`: `out[q]` is the row found, or 0. Ties go to the lowest row.
- `within` and `sector`: `out[q]` is how many rows were found; `rows` lists them in ascending row order per query.
- `total` is every hit of the call: the queries with a hit for `nearest` and `line`, the rows found for the others.

Pass `out` (and `rows`, `measures`) back in on the next call. Slots past the new answer are cleared, so `#out` is the
query count. A call with every table reused and a warm index allocates nothing.

## An army's query mix

The army bench's contract script (`samples/army_bench`, `--script batch`) asks three kinds of question for units in
turn: nearest object, nearest enemy, and everything within 60 m. Groups are mask bits, so an enemy query masks out its
own group:

```lua
local units, masks, enemy = {}, {}, {}   -- filled once: masks[i] = 2 ^ group, enemy[i] = ALL - masks[i]
local xyz, out = {}, {}
local index = regia.spatial_index({ cell = 32 })
local near_enemy = { kind = "nearest", radius = 300, masks = {}, from = {} }
local asking = {}                        -- the rows whose turn it is this tick

function on_tick(dt)
  regia.positions(units, xyz)
  index:build(#units, xyz, masks)
  local from, qmask = near_enemy.from, near_enemy.masks
  for i = 1, #asking do
    from[i], qmask[i] = asking[i], enemy[asking[i]]
  end
  for i = #from, #asking + 1, -1 do from[i] = nil end   -- drop last tick's longer list
  regia.query_batch(index, near_enemy, out)
  -- out[i]: the enemy nearest to asking[i], or 0
end
```

## The shared index

When many mods ask about the same units, the host can build the index once per tick for all of them (ADR-16193).
The host publishes the rows; every mod reads them through one call:

<!-- ignore-reason: fragment: `mods` is the game's `LuaMods` resource and `units` its entity list -->
```rust,ignore
use regia_script_lua::SharedRows;
// Row i + 1 is units[i]; mask bit i % 8 is its group.
let masks = (0..units.len()).map(|i| 1u64 << (i % 8)).collect();
mods.set_shared_rows(Some(SharedRows::new(units).with_masks(masks).with_cell(32.0)))?;
```

```lua
local index = regia.shared_index()          -- the same handle every tick
index:count()                               -- rows the host published
index:generation()                          -- builds so far: a new number means a new snapshot
local x, y, z = index:position(row)         -- nil for a row that is gone
local sx, sy, sz, n = index:group_sum(bit)  -- the sum of the placed rows in mask bit 0 to 63, and how many
local out = regia.query_batch(index, spec)  -- the same specs and answers as a script-built index
```

- At the start of each fixed tick, before any mod runs, the host reads every published row's position once and builds
  one index. Every mod, serial or parallel, reads that snapshot: a mod's writes during the tick show in the next
  snapshot, not this one.
- A row whose entity is gone or has no finite position is not placed, exactly like a `nil` row of `index:build`.
- `group_sum` adds the placed rows' positions in row order in double precision, the same sums a script gets by adding
  the numbers of a `regia.positions` table row by row, bit for bit.
- Costs: `index:position` 1 instruction, `index:group_sum` 1; queries cost as below. The host's build time shows under
  `shared` in `lua.query_stats`; the trace span is `lua_mods.shared_snapshot`.
- Before the host publishes rows, `count` is 0 and `regia.query_batch` refuses the index with `lua_bad_value`.
- `LuaMods::set_shared_rows` refuses more than 65,536 rows, more masks than rows, or a radius or cell that is not
  finite (or a cell of 0 or less) with `bad_value`. `None` stops publishing and empties the snapshot at once; new
  rows show at the next tick's build, and until then the index (and `shared` in `lua.query_stats`) still holds the
  previous rows.

`regia.positions` and `index:build` keep working for older mods, and each logs one deprecation line per mod the first
time it runs. A mod that moves to the shared index replaces `regia.positions(units, xyz)` and `index:build(n, xyz,
masks)` with `regia.shared_index()`, reads centroids with `index:group_sum` instead of a loop over `xyz`, and keeps
its `regia.query_batch` calls as they are. The answers and the state hash stay the same when the host publishes the
rows in the order the mod built them.

## When one mod is still too slow

A batch moves the questions onto the compute threads, but the rest of the script (the loops that fill `from`, read
`out` and send orders) still runs on one thread, because one Lua state never runs on two. When `lua.list` shows one
mod's `tick_ms` still over budget, split its units across several mods that tick in parallel
([Parallel mods](lua-parallel-mods.md)):

1. Make N copies of the mod with ids in a row (`squad0` to `squad3`), each with `parallel_tick: true` in its
   `luamod.ron`. Give no serial mod an id between them, or it splits the group.
2. Give each copy its own share of the units. Pass the share as a constant at the top of `main.lua` (`local FIRST,
   STEP = 0, 4`) and take units `FIRST, FIRST + STEP, ...`, so the shares do not depend on the order units were found
   in.
3. Every copy needs an index of **every** unit, because enemies and neighbours are in other copies' shares. Use the
   shared index, which the host builds once per tick for every copy; a copy that builds its own index pays 2
   instructions per row and one pass over the positions, N times over.
4. Each copy asks the questions and sends the orders for its own units only.

What changes:

- A copy reads the world as it was when the group started. It never sees another copy's writes from the same tick,
  only from the next one. Questions about positions are not affected: positions change in the physics step, not in
  the script.
- Writes and events are applied in mod id order, then call order. The result does not depend on the thread count, but
  it is not the one-VM result: each copy has its own `math.random` stream and its own instruction budget. Record a new
  state hash after the split.
- The memory cap and instruction budget (`LuaLimits`) apply to each copy on its own, not to the army as a whole.
- The query workers are shared by every mod (`LuaMods::set_query_workers`). Copies that ask at the same moment take
  turns on the pool, so splitting helps the script code most, and the questions least.


The answers do not depend on the number of compute threads, on the cell size or on the machine: the queries run in
fixed chunks of 16 and come back in input order, and distances are `f32` sums in a fixed order. A lockstep or replayed
game gets the same bits everywhere. Positions are rounded to `f32` when the index is built, so a script that compares
against its own Lua (double) arithmetic can see a different answer for a row at exactly the edge of a radius.

## Cost

- `index:build`: 16 instructions plus 2 per row.
- `regia.query_batch`: 16 instructions plus 4 per query, plus 1 per hit.

The host time of both shows in `lua.query_stats`. The worker cap is shared by every mod; 0 (the default) uses every
compute thread and the calling one. The host can set it with `LuaMods::set_query_workers`. A mod with three rows,
after one build and one batch of three queries, on a 16-thread pool:

```json,ignore
{ "method": "lua.query_stats", "params": { "mod": "squad0" } }
→ { "plugin": true, "workers": 0, "max_index_rows": 65536,
    "shared": { "rows": 0, "placed": 0, "builds": 0, "last_ms": 0.0, "host_ms": 0.0 },
    "mods": [{ "id": "squad0", "builds": 1, "rows": 3, "calls": 1, "queries": 3,
               "hits": 3, "workers": 17, "host_ms": 0.04 }] }
```

`workers` in the params sets the cap (`0` for the default); the answers stay the same.

## Example calls

One line per call, in the `method.name { params }` form (on the command line,
`regia agent call lua.query_stats '<params json>'`). Every param is optional; without `mod` the answer lists every mod.

```text
lua.query_stats
lua.query_stats {"mod": "squad0"}
lua.query_stats {"workers": 4}
```

## Errors

A refused call raises `lua_bad_value` (which disables the mod unless the script uses `pcall`): an unknown `kind`, a
missing `radius`, both or neither of `from` and `at`, an odd-length `at`, a row number outside the index, a negative
reach, a mask that is not a whole number from 0 to 2^53 - 1, a missing `dirs`, `cos_half` or `to`, more than 4,096
queries, a non-finite position, an index that has not been built (or a shared index before the host publishes rows), or an answer that would list more than 65,536 hits
in `rows` and `measures` (`MAX_LISTED_HITS`; ask fewer queries per call, a smaller radius or a narrower mask). A call
that lists nothing counts at most 1,048,576 hits. A build that takes the mod's indexes past 524,288 rows together is
refused the same way. A refused call stores nothing.

Each hit costs one instruction. A call that finds more than the budget has left stops looking and fails with
`lua_instruction_budget`.

The answers are stored with the mod's memory cap lifted, since under a cap every stored number costs two
allocations; the cap is checked again before the call returns. A call that took the mod over its cap fails with
`lua_memory`, like any other allocation over the cap. `regia.positions` stores the same way. `lua.query_stats` answers `F0002` for a bad
`workers` and `F0003` for an unknown `mod`.
