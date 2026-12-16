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
                     "affines": 101 } }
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

The counters do not depend on timing, so a test can assert them. In `ChangeTicks` mode with 100
parents of 100 `Static` children each, a frame that moves one parent reads one entity
(`snapshot_gets: 1`) and recomputes that parent's 101 entities; the other 10 000 are not touched
(`propagate::tests::change_ticks_mode_reads_only_the_moved_subtree`). A body that physics moves is
propagated in `ChangeTicks` mode (`regia_physics` suite `change_tick_propagation`).

## When to use which

- Use `ChangeTicks` in large worlds where few entities move per frame.
- Keep `Snapshot` when some system writes transforms with `bypass_change_detection` and cannot be
  changed. Snapshot finds every change by value.
- Mark level geometry that never moves with `Static` in either mode.
