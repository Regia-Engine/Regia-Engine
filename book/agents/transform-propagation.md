# Transform propagation (agents)

`regia_scene::propagate::propagate_transforms` computes `GlobalTransform`,
`PreviousGlobalTransform` and `InheritedVisibility` once per frame in
`PostUpdate/TransformPropagate` (`specs/14` A1). It walks only the dirty subtrees. How it finds them
is set by the `PropagationMode` resource:

| Mode | Finds dirty entities by | A clean frame costs |
|---|---|---|
| `Snapshot` (default, no resource) | comparing every non-`Static` entity's `Transform`, `Visibility` and parent with last run's values | one comparison per non-`Static` entity |
| `ChangeTicks` | reading only the entities whose `Transform`, `Visibility`, `ChildOf` or `Static` change tick moved since the last run, plus entities that lost one of those components | one change-tick check per entity, no component reads |

```rust
use regia_scene::prelude::*;

fn opt_in(app: &mut regia_app::App) {
    app.insert_resource(PropagationMode::ChangeTicks);
}
```

Both modes produce the same transforms and visibility, and both leave `Static` entities out of the
per-run scan: an unchanged static subtree is never read, and a moved static is still found through
its change tick or a removal. The mode can change between frames.

In `ChangeTicks` mode a `Transform` written through `bypass_change_detection` is not propagated.
Physics write-back (`regia_physics` step) writes body poses through change detection, and only when
the pose moved, so a sleeping body leaves its tick alone and a moving one is found.

## Reading the counters

`play.get_diagnostics` carries `propagation` when the scene plugin's propagation cache exists:

```json
play.get_diagnostics {}
→ { "...": "...",
    "propagation": { "mode": "change_ticks", "tracked": 1, "changed": 1, "roots": 1,
                     "visited": 101, "recomputed": 101, "settled": 0, "snapshot_gets": 1,
                     "affines": 101, "parallel": false, "workers": 1, "dirty_roots": 1,
                     "path": "serial", "propagation_ms": 0.04 } }
```

| Key | Meaning |
|---|---|
| `mode` | `snapshot` or `change_ticks`. |
| `tracked` | Entities compared with their snapshot this run: the scan plus the entities read for a moved tick or a removal. |
| `changed` | Entities whose transform, visibility or parent link changed since the previous run. |
| `roots` | Propagation roots the walk started from. |
| `visited` | Entities the walk visited. |
| `recomputed` | Entities whose `GlobalTransform` was recomputed. |
| `settled` | Entities whose `PreviousGlobalTransform` caught up after they stopped moving. |
| `snapshot_gets` | Per-entity component reads for a changed tick or a removal. 0 on a clean frame. |
| `affines` | `Transform::compute_affine` calls during the walk. |
| `parallel` | `true` when the walk split the dirty root subtrees across the compute task pool. |
| `workers` | Workers the walk used: `0` when no root was dirty, `1` on the calling thread, 2 or more when `parallel`. |
| `dirty_roots` | Dirty or not yet resolved roots the walk started from. |
| `path` | `serial` or `batched`. `batched` packs dirty roots by descendant count and composes each chunk into a contiguous buffer (ADR-16442). |
| `propagation_ms` | Wall time of the last run, in milliseconds. A diagnostic, not a budget: tests assert the other keys. |

The counters do not depend on timing, so a test can assert them. In `ChangeTicks` mode with 100
parents of 100 `Static` children each, a frame that moves one parent reads one entity
(`snapshot_gets: 1`) and recomputes that parent's 101 entities; the other 10 000 are not touched
(`propagate::tests::change_ticks_mode_reads_only_the_moved_subtree`). A body that physics moves is
propagated in `ChangeTicks` mode (`regia_physics` suite `change_tick_propagation`).

## Parallel walk

Every root owns a disjoint subtree, so the walk can split dirty roots across the compute task
pool. The batched path (ADR-16442) groups whole roots into chunks of similar descendant count, one
chunk per worker, and each worker writes `parent * local` into its own slice of a contiguous
buffer. The calling thread then writes that buffer into components, in buffer order, with the same
insert order as the serial walk. A single dirty root stays serial: a parent-child chain cannot be
split without a barrier. The output is bit-equal to the serial walk for any worker count
(`propagate::tests::parallel_walk_is_bit_equal_to_serial_for_every_worker_count`,
`propagate::tests::random_hierarchies_match_the_serial_walk`).

The batched walk is opt-in: the default is the serial walk (`max_workers: Some(1)`). Below
`min_nodes` visited nodes the chunked walk returns without writing and the serial walk runs.
Measure on your own hardware before you opt in. ADR-16261 records why the earlier per-entity
parallel walk lost to the serial one.

The `PropagationParallelConfig` resource controls when the walk fans out:

| Field | Default | Meaning |
|---|---|---|
| `min_dirty_roots` | `DEFAULT_PARALLEL_MIN_ROOTS` (16) | Below this many dirty roots the walk stays on the calling thread. |
| `min_nodes` | `DEFAULT_PARALLEL_MIN_NODES` (512) | Below this many visited nodes the walk stays on the calling thread. |
| `max_workers` | `Some(1)` (serial) | Upper bound on workers; `None` uses the pool size, `Some(1)` is the serial walk. |

```rust
use regia_scene::propagate::{
    DEFAULT_PARALLEL_MIN_NODES, DEFAULT_PARALLEL_MIN_ROOTS, PropagationParallelConfig,
};

fn opt_in_to_parallel(app: &mut regia_app::App) {
    app.insert_resource(PropagationParallelConfig {
        min_dirty_roots: DEFAULT_PARALLEL_MIN_ROOTS,
        min_nodes: DEFAULT_PARALLEL_MIN_NODES,
        max_workers: None,
    });
}
```

`propagate_transforms_serial` is the single-threaded reference. `propagate_transforms_with_pool`
runs the walk on a caller-supplied pool. The engine benchmark
(`cargo run --release -p regia_scene --example propagate_par_bench`) compares both and exits with
an error if any parallel digest differs from the serial one.

## When to use which

- Use `ChangeTicks` in large worlds where few entities move per frame.
- Keep `Snapshot` when some system writes transforms with `bypass_change_detection` and cannot be
  changed. Snapshot finds every change by value.
- Mark level geometry that never moves with `Static` in either mode.
