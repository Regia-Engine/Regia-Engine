# Parallel mods (`parallel_tick`, batch calls)

Two ways to make Lua mods that handle many units cheaper: let mods tick at the same time on several threads, and read
or write many entities in one call. Both are optional. [Lua mods](lua-mods.md) has the basics; the decision is
ADR-16075.

## Letting a mod tick in parallel

Set `parallel_tick` in the mod's `luamod.ron` (format version 2):

```ron
(
    format_version: 2,
    id: "example.patrol",
    name: "Patrols",
    version: "1.1.0",
    entry: "main.lua",
    api_version: 1,
    parallel_tick: true,
)
```

Only `on_tick` runs in parallel. `on_start`, `on_update`, event handlers, script-component hooks and `on_snapshot` run
one mod after the other, as before.

Mods still run in id order. Neighbours in that order that set `parallel_tick` form a group; the mods of a group run at
the same time. A mod without the flag runs alone at its place: after the group before it, before the group behind it.
Serial mods between parallel ones split the group, so choose ids that keep parallel mods next to each other. A disabled
mod does not split a group.

## What a parallel mod sees

- **The world as it was when its group started**, plus its own writes of this tick. `e:position()` after
  `e:set_position(v)` answers `v`; `regia.find` finds an entity the mod has just spawned.
- **Never another group member's writes of this tick.** They show on the next tick.
- When every mod of the group is done, the writes are applied in mod id order. Two mods that move the same entity: the
  mod with the later id wins, as in a serial tick.

What differs from a serial tick:

- Mods that read each other's writes within one tick see them one tick later. Leave `parallel_tick` off for a mod that
  needs the answer in the same tick, or send an event.
- A write is checked against the mod's own view. If a mod with an earlier id despawned the entity, or attached a
  component to it, in the same tick, the call still returned `true` but the write does nothing.
- `e:id()` of an entity spawned in the running `on_tick` is an error (`lua_runtime`, which disables the mod): its bits
  are not known yet. The handle itself works everywhere else, and `e:id()` works from the next call on.
- An entity the mod has just spawned comes after the others in `regia.find` and in lists of entities.

Everything else holds per mod as before: the instruction budget, the memory cap, the watchdog, the entity cap and
`math.random`, which is seeded per mod. A mod that fails is disabled, the writes it made before the error stay, and the
others carry on.

The outcome does not depend on the number of threads or on which mod finishes first. A group gives the same world as a
serial tick when its mods do not read each other's writes.

## The host's side

<!-- ignore-reason: fragment of a game's setup: `app` and the loaded `mods` come from the game -->
```rust,ignore
app.add_plugins(
    LuaModsPlugin::new(mods)
        .with_parallel_ticks(true) // the default; false runs every mod serially
        .with_tick_workers(4),     // 0, the default: one per compute thread
);
```

Without the plugin: `LuaMods::set_parallel_ticks`, `set_tick_workers` and `tick_times`. A world of your own takes part
when its `ModWorld::view` returns a `ModWorldView`, the read-only half of the trait; without one, every mod runs
serially.

## Batch calls

Each call from a script into the engine has a fixed cost. These four do the work for a whole list of entities in one
call. They work in every mod, parallel or not, and in every hook.

| Lua | What it does |
|---|---|
| `regia.positions(entities [, out])` | Returns `out, found`: `out[3i-2]`, `out[3i-1]`, `out[3i]` are x, y, z of `entities[i]`. Deprecated: logs one line per mod on first use; read the host's [shared index](lua-query-batch.md#the-shared-index) instead. |
| `regia.set_positions(entities, xyz)` | Moves `entities[i]` to the three numbers at `3i-2`; returns how many moved. An entity whose x is `nil` stays. |
| `regia.get_props(entities, component, key [, out])` | Returns `out, found`: `out[i]` is property `key` of the [script component](lua-component-props.md) on `entities[i]`. |
| `regia.set_props(entities, component, key, values)` | Sets property `key` to `values[i]`; returns how many were set. A `nil` value leaves the property. |

- `entities` is an array of entity handles, at most 4,096 (`MAX_BATCH_ENTITIES`).
- An entity that is gone, or has no position or no such component, leaves `nil` in its slots, so `#out` is not
  reliable; loop to `#entities`.
- Pass `out` to reuse a table and make no garbage. Slots past the last entity keep what they held.
- A value that is refused (a non-finite number, a wrong type, an unknown key) raises `lua_bad_value` and nothing is
  written.
- A batch call costs 16 instructions, like any world call, plus 4 per entity. `regia.set_props` and
  `e:set_prop` also cost 1 instruction per 64 bytes of the values they write.
- One `regia.set_props` call takes at most 8 MiB of values; past that it raises `lua_bad_value` and writes nothing.

```lua
local units, xyz = {}, {}

function on_start()
  for i = 1, 30 do
    units[i] = regia.spawn("unit" .. i, regia.vec3(i, 0, 0))
  end
end

function on_tick(dt)
  regia.positions(units, xyz)
  for i = 1, #units do
    local x = xyz[3 * i - 2]
    if x then xyz[3 * i - 2] = x + dt end
  end
  regia.set_positions(units, xyz)
end
```

## Reading the cost

`lua.list` reports the last tick:

```json,ignore
{ "method": "lua.list" }
→ { "parallel": { "enabled": true, "workers": 0,
      "last_tick": { "wall_ms": 0.9, "mods_ms": 5.2, "apply_ms": 0.1,
                     "parallel_groups": 1, "parallel_mods": 14, "workers": 8 } },
    "mods": [{ "id": "example.patrol", "parallel_tick": true, "tick_ms": 0.4 }] }
```

- `wall_ms` is how long all `on_tick` calls took together, applying included. `mods_ms` adds up the mods' own times, which
  is what one thread would need. `apply_ms` is the part spent applying buffered writes.
- `tick_ms` is one mod's last `on_tick`. Start with the mod that has the highest value: a group is never faster than its
  slowest mod.
- `parallel.workers` is the cap that was set (0: no cap); `last_tick.workers` is how many threads a group used.
- These are wall-clock readings. They change from run to run; do not steer gameplay by them.

In a trace, the spans are `lua_mods.tick`, `lua_mods.parallel` (one group) and `lua_mods.apply`.

## Hosting Lua in a game-owned simulation

A game that keeps its own simulation (its own entity table, no `regia_ecs` `World`) can still host Lua mods,
`parallel_tick` included. Build `regia_script_lua` without its default `ecs` feature:

```toml
regia_script_lua = { path = "../regia_script_lua", default-features = false, features = ["lua51"] }
```

That build links no ECS crate (`cargo xtask check-lua-core` checks it). It has `LuaMods`, `ModWorld`, `ModWorldView`,
`ModFiles::from_map`/`from_dir`, `ScriptValue` and the rest of the host API. `EcsModWorld`, `LuaModsPlugin` and its
`lua.*` agent methods, save sections and fuzz targets, `ModFiles::from_mods_vfs`, and the ECS derives on
`LuaComponent`, `LuaValue` and `LuaMods` come with `ecs` only. A game-owned host that wants agent methods wires its own.

**Implement two traits on your world.**

- `ModWorld` (read and write; required): `find`, `alive`, `name`, `position`, `set_position`, `spawn` and `despawn`.
  Override `find_cost` (and `find_except`) when the world has a name index. Override `owned`/`owned_count`, the
  entities each mod spawned, so the entity cap, saves and reloads see them; entities the game spawned belong to no
  mod. The component and metadata methods have defaults that answer "none".
- `ModWorldView` (read-only, `Sync`; needed for `parallel_tick`): the reads of a parallel group. Return it from
  `ModWorld::view`; `None` runs every mod serially. Its answers must equal the `ModWorld` methods of the same name.

**Entity handles are yours.** A handle is any `u64` the world issues, for example `generation << 32 | slot`, as long
as a stale handle is not alive. Two patterns belong to the host: handles whose high 32 bits are all ones stand for
entities spawned during a running parallel tick, and `u64::MAX` for none. Never issue them: retire a slot before its
generation reaches `0xffff_ffff`.

**Drive the tick yourself.**

<!-- ignore-reason: fragment of a game's loop: `world`, `files` and `shells` come from the game -->
```rust,ignore
let mut mods = LuaMods::new(seed, LuaLimits::default());
for files in mod_folders {
    mods.load(files, &mut world)?; // runs on_start
}
mods.set_tick_workers(4); // 0, the default: one per compute thread
loop {
    // Optional: what `regia.snapshot()` returns this tick.
    mods.publish_snapshot(&mut world, snapshot_of(&world))?;
    mods.call_tick(&mut world, dt);
    let times = mods.tick_times();
}
```

**What `parallel_tick` asks of scripts.** Only `on_tick` runs in parallel. A grouped mod reads the world as it was when
its group started, plus its own writes; it never sees another member's write of the same tick. Every member's writes
are buffered and replayed on your world in mod id order, then call order, after the group finishes, so your
`ModWorld` methods are only ever called from the thread that called `call_tick`. A script that must react to
another mod's move in the same tick is serial (`parallel_tick: false`), or reads it next tick.

**The cost.** `examples/game_owned_world.rs` is a match on a `Vec`-backed world: 200 vehicles, 8 player mods of 25
vehicles with `parallel_tick` (each reads every vehicle and every shell and moves its own), and one serial referee that
fires, moves, despawns and refires about 100 shells. `cargo bench -p regia_script_lua --no-default-features --features lua51 --bench
mods_tick -- match` measures one tick (snapshot plus every `on_tick`):

| Calls  | Mode      | 6 idle cores: median / p95 ms | Busy 32-thread desktop: median / p95 ms |
| ------ | --------- | ----------------------------: | --------------------------------------: |
| batch  | serial    |                  3.64 / 5.10  |                             3.19 / 9.61 |
| batch  | 2 workers |                  3.19 / 7.07  |                             4.24 / 9.50 |
| batch  | 4 workers |                  1.92 / 4.86  |                             3.10 / 5.98 |
| batch  | 8 workers |                  1.79 / 4.38  |                             3.87 / 9.03 |
| handle | serial    |                 11.31 / 13.83 |                            6.28 / 18.01 |
| handle | 2 workers |                 10.83 / 13.38 |                            7.43 / 12.95 |
| handle | 4 workers |                  7.22 / 9.64  |                            7.08 / 10.84 |
| handle | 8 workers |                  6.10 / 7.39  |                            7.55 / 12.52 |

Release build, 400 ticks after 100 warm-up ticks. "6 idle cores": the bench pinned to six idle cores of a 128-thread
server whose other cores were busy (so 8 workers share 6 cores). "Busy desktop": a 32-thread desktop running other
builds (load average about 43), unpinned. The two machines have different cores, so compare rows within a column.

Batch calls are the first win: on the idle cores they cut the serial tick to a third (3.6 ms against 11.3 ms).
Parallel ticks then halve it at 4 workers or more, as long as the workers get cores of their own; on the busy desktop
they barely moved the median, because each player mod does a fraction of a millisecond of work and the workers had to
wait for cores. Measure on your own host and your own mods; the numbers depend on how much of each mod's time is its
own Lua rather than calls to the world.
