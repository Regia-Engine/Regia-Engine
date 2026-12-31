# Deterministic parallel schedules

`deterministic_parallel` (ADR-16078) runs the systems of a schedule in parallel when their data access
does not conflict, and the world after every run is the same as the one the `single_threaded` executor
gives for the same schedule order: same entity ids, same component values, same messages in the same
order. A lockstep or replayed simulation can use the cores without making its hash depend on thread
timing. Desktop Linux, Windows and macOS request it by default (ADR-16525). Android, iOS and a Steam
Deck stay on `single_threaded` unless `REGIA_SCHEDULE_EXECUTOR` or `executor.set` names this executor.

Ask for it from a host or over the agent protocol (see [Schedule executor](schedule-executor.md)):

```rust,wrap
use regia_app::{App, ScheduleExecutor};

let mut app = App::new();
app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
```

```sh
regia agent call executor.set '{ "executor": "deterministic_parallel", "threads": 8 }'
```

`threads` picks where the waves run. A new desktop app stores `min(available_parallelism - 1, 4)`, at
least 1. An explicit `0` uses the engine's compute pool (`ScheduleExecutorSetting::new` and
`executor.set` with `"threads": 0`). `1` runs every system on the calling thread, and `n` builds a
dedicated pool of `n - 1` worker threads that the calling thread joins. The thread count never
changes the result. `executor.set` with `"executor": "default"` and no `threads` puts the cap back.

## How it runs a schedule

1. When the schedule is built, a build pass records its ordering edges and whether it has run conditions.
2. The executor cuts the system list at sync points (`ApplyDeferred`) and exclusive systems, which run
   alone. Inside each piece it gives every system a level: one more than the highest level of any earlier
   system it conflicts with or is ordered after. Systems of one level form a wave and run together.
3. Systems with `Commands` or other deferred buffers, and systems with `NonSend` data, run on the calling
   thread in schedule order; a later deferred system is never placed in an earlier wave than a previous
   one. Entity ids from `Commands::spawn` are therefore handed out in the same order as on one thread.
4. Buffers are applied at sync points and at the end of the schedule, one system after another in
   schedule order. Sync points (`ApplyDeferred`) with no deferred system since the previous apply
   are elided while preserving transitive ordering edges, and systems without deferred buffers are
   skipped during commit.
5. Single-system waves and tiny multi-system waves (whose off-caller work is below 10 us after the
   initial probe) run inline on the calling thread to avoid pool wake/join overhead; if a wave's
   measured work grows, it returns to the pool on the next run. When a multi-system wave has no
   main-lane systems, the calling thread runs the heaviest job inline and spawns only the remaining
   jobs. When `ComputePool` already has `threads - 1` workers, the executor reuses it instead of
   spawning a second pool (ADR-16467).
6. When `deterministic_parallel` runs with more than one thread and the host left
   `PhysicsSettings::execution` at its default (`Strict`), `step_physics` promotes its narrowphase,
   solver, query-index sync, and sensor overlap passes to bit-identical `Fast` parallel execution
   (unless the build enables `physics-cross-platform-determinism`). Explicit host overrides stay
   untouched.

Change ticks still advance per system run, so their absolute values depend on which system started
first. Every comparison a system makes (`Changed`, `Added`, `is_changed`) has the same outcome as on one
thread, because two systems whose access conflicts always run in schedule order.

## Rules for game code

A schedule that runs deterministically on one thread runs deterministically under this executor when
it follows these rules:

- **No ambiguous pairs.** Every two systems whose access conflicts must be ordered (`.before`,
  `.after`, `.chain()`, or sets). The executor checks this when it installs and after every rebuild. A
  schedule with ambiguous pairs is refused: it runs single-threaded, `executor.get` lists it under
  `deterministic_parallel.rejected`, and the log names the schedule and each pair with the component
  or resource the two systems share (`whole world` when one system takes `&mut World`). Each pair is
  `{"a", "b", "conflicts", "exclusive"}` with short system names sorted so `a` <= `b`. Pairs silenced with
  `ambiguous_with` or `allow_ambiguous_component` are not reported; the executor still runs them in
  schedule order, so they stay deterministic for a fixed schedule order, but the result can change when
  the order does.
- **Spawn through `Commands`.** Do not reserve entities through `&Entities` in a system without
  deferred buffers, and do not spawn through `ParallelCommands` from par-iteration tasks: both take ids in
  the order threads arrive. `ParallelCommands` itself is fine for despawns and inserts on known entities.
- **No thread or global RNG.** Draw random numbers from a seeded generator in a resource or component,
  advanced by systems that are ordered relative to each other.
- **Do not store absolute ticks.** Keep `Tick` values out of game state and hashes; compare them only
  through change detection.
- **Register components and resources at startup.** Components a system names are registered when the
  schedule is built, in order. A component first registered from a running system through the world's
  queued registrator would get its id in thread arrival order; register such types in a plugin instead.
- **Ordered reductions inside a system.** A system that fans out with `par_iter` or `par_chunks` and
  sums floats must combine the parts in a fixed order (per chunk, then chunk order), as on any executor.
- **Run conditions run serially.** A schedule with any run condition, on a system or a set, runs on the
  inner single-threaded executor (`mode: serial_conditions`). It stays deterministic, without the
  speed-up. Put conditioned systems into another schedule to keep the main one parallel.

`DefaultPlugins` locks conflicting pairs on all 10 non-empty schedules (`First`, `Lifecycle`,
`OnLevelUnloading`, `FixedUpdate`, `Startup`, `Render`, `Last`, `PreUpdate`, `Update`, and
`PostUpdate`; ADR-16559, ADR-16664). `pin_deterministic_order` stores, per schedule, the short
names of the systems in the order the single-threaded executor runs them. At build time it computes
edges on a local clone of the dependency DAG: conflicting pairs get a strict edge, and any barrier
(`ApplyDeferred` / exclusive) or main-lane (`Commands` / `!Send`) swap introduced by Tarjan's DFS
is stabilized with forward-only edges (costing zero parallelism because the executor already
serializes barriers and main-lane systems). Edges are applied only when every remaining swapped
pair commutes; disjoint `Send` systems inside each barrier segment receive no extra edges and share
parallel waves. A system added later is not in the list, so a new pair refuses the schedule again
instead of running in an unspecified order. `ambiguous_with` is not used to hide real conflicts.
Another set of systems (a Cargo feature, a platform, `REGIA_KEEP_RESIDENT=0`) can change the order of
systems that no edge orders. `pin_deterministic_order_recorded` takes one list per such set and uses
the first that equals the live order. If no list equals it, the schedule runs single-threaded.
An app with `regia_terrain::TerrainPlugin` and `WaterPlugin` has lists of its own for the five schedules those plugins add
systems to (`FixedUpdate`, `PreUpdate`, `Update`, `PostUpdate` and `Render`).
The editor binary stores its own lists for all 8 non-empty schedules (`First`, `FixedUpdate`,
`Render`, `Startup`, `Update`, `PreUpdate`, `PostUpdate`, and `Last`). Schedules that carry a run
condition (such as `Render`'s `draw_capsule_gizmos`) are accepted with zero rejections and execute
deterministically in `serial_conditions` mode.

A system that panics inside a wave does not stop the other systems of that wave; its panic goes to the
schedule's error handler like on the single-threaded executor.

## Read the plan

`executor.get` reports, per schedule, `mode` (`pending`, `parallel`, `serial_conditions`,
`serial_unknown_system`, `serial_stepping`), `systems`, `waves`, `widest_wave` and `pool_systems`.
The latest run also reports `work_us` (time inside systems), `wait_us` (pooled jobs' queue wait plus
the calling thread's join after its own jobs), `commit_us` (deferred buffers applied in schedule
index order) and `parallel_jobs` (jobs that shared a wave while a pool thread was available).
`jobs` lists each system of that run: `name`, `work_us`, `wait_us` and `pooled`.
A schedule with one wide wave and few main-thread systems gains the most; a schedule where every system
has `Commands` runs all of them on the calling thread.

```json
{ "executor": "deterministic_parallel", "requested": "deterministic_parallel", "pending": false,
  "deterministic_parallel": { "threads": 8, "applied_threads": 8,
    "schedules": [ { "schedule": "Update", "mode": "parallel", "systems": 34, "waves": 6,
                     "widest_wave": 12, "pool_systems": 26, "work_us": 840, "wait_us": 120,
                     "commit_us": 40, "parallel_jobs": 18 } ],
    "jobs": [ { "schedule": "Update", "name": "steer_units", "work_us": 90, "wait_us": 4, "pooled": true } ],
    "rejected": [ { "schedule": "PostUpdate", "reason": "ambiguous",
      "pairs": [ { "a": "move_units", "b": "steer_units", "conflicts": ["Unit"], "exclusive": false } ] } ] } }
```

## Errors

`executor.set` answers `invalid_params` when `executor` is not a known name or `threads` is not an
integer from 0 to 256. A refused schedule is not an error of the call: it is reported in `rejected`.
