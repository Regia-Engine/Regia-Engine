# Queries for many units

A game with hundreds of units asks the same few questions for every unit each tick: who is nearest,
who is in front of me, is my line of fire free. Asking them one call at a time keeps the work on one
thread. Two batch calls answer all units at once, on several threads, with the same answers:

| Question | Where | Batch |
|---|---|---|
| Nearest unit, units in range, units in a cone, units along a line or a swept sphere | `DetSpatial`, a lockstep-safe index of unit positions | `regia_phys_core::spatial_batch::SpatialBatch` (also `regia_detsim::spatial_batch`) |
| Ray casts, shape casts and overlaps against terrain, props and bodies | the physics world | `raycast_batch`, `shapecast_batch`, `overlap_batch` on `WorldQueries` and `PhysicsQuery` |

Answers come back in the order of the questions. They do not depend on the number of threads: a
batch on a thread pool returns the same bits as the same queries one after another.

## Recipe

Build the index once per tick, then run one batch per question.

<!-- ignore-reason: a game's AI system: `Unit` and its accessors come from the game -->
```rust,ignore
use regia_phys_core::broadphase::BroadBody;
use regia_phys_core::spatial::{DetSpatial, SpatialRow};
use regia_phys_core::spatial_batch::{SpatialBatch, SpatialQuery};
use regia_physics::{BatchOptions, ComputeExecutor, PhysicsQuery, RayQuery};

const SIGHT: f32 = 120.0;

fn pick_targets(units: &[Unit], index: &mut DetSpatial, batch: &mut SpatialBatch, physics: &PhysicsQuery) {
    // 1. One row per unit. The group mask is what queries filter on, here the team.
    let rows: Vec<SpatialRow> = units
        .iter()
        .enumerate()
        .map(|(slot, u)| SpatialRow { slot, body: u.body(), group_mask: 1 << u.team, flags: 0 })
        .collect();
    if index.build(&rows).is_err() {
        return; // a slot repeats or is out of range
    }

    // 2. Every unit's nearest enemy. Query `i` is unit `i`.
    batch.clear();
    for u in units {
        batch.push(SpatialQuery::nearest(u.body(), SIGHT, !(1 << u.team)));
    }
    batch.run(index, &ComputeExecutor);

    // 3. Every line of fire in one call.
    let (shooters, lines): (Vec<usize>, Vec<RayQuery>) = units
        .iter()
        .enumerate()
        .filter_map(|(i, u)| {
            let target = &units[batch.first(i)?.slot];
            Some((i, RayQuery::between(u.muzzle(), target.chest()).excluding(u.entity)))
        })
        .unzip();
    let hits = physics.raycast_batch(&lines, &BatchOptions::new().exclude_sensors());

    // 4. Read the answers in order, on this thread.
    for (&shooter, hit) in shooters.iter().zip(&hits) {
        let target = batch.first(shooter).map(|t| units[t.slot].entity);
        let free = hit.as_ref().is_none_or(|h| Some(h.entity) == target);
        // give the order ...
    }
}
```

- Keep the `SpatialBatch` between ticks. It reuses its buffers: with `SerialExecutor`, a warm batch
  allocates nothing.
- Change the world only in step 4, after the batches. Every query of a batch sees the same state.
- Ask only what you need. At 30 ticks per second, a unit that looks for a new target twice a second
  asks fifteen times less often than one that looks every tick.

## The spatial index

`SpatialQuery` has one constructor per question. Each documents its exact test:

| Constructor | Answer | `SpatialHit::measure` |
|---|---|---|
| `nearest(point, max_r, mask)` | the nearest row center, ties to the lowest slot | squared distance |
| `within(center, r, mask)` | every row in reach, by slot | squared distance |
| `sector(apex, dir, cos_half, r, mask)` | every row in the cone, by slot | squared distance |
| `segment_first(from, to, r, mask)` | the first row on the path | fraction of the path |
| `segment_all(from, to, r, mask)` | every row on the path, nearest first | fraction of the path |
| `swept_sphere(from, to, r, mask)` | the first row a 3D sphere touches | fraction of the path |

`.excluding(slot)` leaves out the asking unit. `run_filtered` takes a test on the query number and the
row for rules a mask cannot express. `first(i)` and `hits(i)` read answer `i`.

`run` takes a `TaskExecutor`. Pass `SerialExecutor` to stay on the calling thread, or
`regia_physics::ComputeExecutor` to use the engine's compute pool. A lockstep peer may use either one:
the hits and the counters in `SpatialBatch::stats()` are the same.

Waking the pool costs about as much as a few hundred nearest queries. On a busy 64-core desktop the
calling thread was as fast as the pool up to about 400 units, and at 800 units the pool took 1.6 ms
where the calling thread took 2.4 ms. Run the bench below on your target machine before you choose.

To write your own parallel loop, give each thread a `QueryScratch` and query through
`index.reader(&mut scratch)`. The reader has the same queries as the index and needs only `&DetSpatial`.

## The physics world

`RayQuery`, `ShapeCastQuery` and `OverlapQuery` hold one question each, with an optional entity to
leave out. `BatchOptions` holds what all of them share: layers, sensors, excluded entities, simple or
complex geometry, an optional predicate and the executor. The meaning is the same as in `QueryFilter`.

- A predicate takes the query number and the entity. Worker threads call it at the same time, so it
  must depend on nothing that changes during the batch.
- The default executor is the compute pool. A batch of up to `QUERY_BATCH_CHUNK` queries runs on the
  calling thread.
- A batch may run inside a system or a pool task. Do not hold a lock that another pool task may want
  while it runs.
- A refused question, such as a ray without a direction, answers `None` (or an empty list) and keeps
  its place.

## Reading the cost

[`physics.stats`](physics.md#world-stats-and-determinism) reports the last completed frame:

```json
{}
→ { "queries_last_frame": 600, "query_batches_last_frame": 3, "query_ms_last_frame": 0.4, "...": "..." }
```

`queries_last_frame` far above `query_batches_last_frame` times a few hundred means queries still go
out one at a time. The editor's profiler charts the same numbers as `queries` and `query_ms` in the
Physics module ([profiler](profiler.md)). In a trace, batches are the `physics_query_batch` and
`spatial_batch` spans. `SpatialBatch::stats()` counts candidates and cells for the index.

Compare the modes on your machine:

```sh
cargo bench -p regia_physics --bench many_unit_queries -- --units 200,400,800
```
