# Terrain build reports

`terrain.build_report` and `terrain.estimate` report a synthetic heightfield bake. They do not
change `terrain.bake_report`, which is the cook's `TerrainBakeReport`. Both new methods are
read-only. `terrain.build_report` is heavy. `terrain.estimate` is light and allocates no
heightfield.

The report follows the `procgen.report` conventions: each step has an `id`, a duration, and
warnings as `{reason, message}` (each reason at most once on that step). Totals repeat the
step count, the summed duration, the peak and the warning codes once each. The seed is the
plan's seed. The height samples are not in the JSON.

```json
{"method":"terrain.estimate","params":{"resolution":8,"steps":["mountains","droplet"],"platform":"desktop","seed":1,"droplets":1}}
```

```json
{"method":"terrain.build_report","params":{"resolution":8,"steps":["mountains","droplet","thermal"],"platform":"desktop","seed":11,"droplets":1,"thermal_iterations":0,"talus":1000000000}}
```

`terrain.build_report` returns:

<!-- not-a-request -->
```json
{"seed":11,"resolution":8,"platform":"desktop","budget_bytes":1073741824,"steps":[{"id":"mountains","ms":0,"peak_bytes":256,"warnings":[]}],"totals":{"steps":1,"ms":0,"peak_bytes":256,"warnings":[]}}
```

`terrain.estimate` returns `resolution`, `platform`, `budget_bytes`, `estimate_bytes`,
`over_budget` and `steps` of `{id, peak_bytes}`. `over_budget` is true when
`estimate_bytes` is above `budget_bytes`. The call still succeeds.

## What the estimate counts

The figure is the buffers the existing generate functions hold at once, from the resolution
`n` and the step list:

- `mountains` allocates a new `n²` `f32` grid while the previous grid, if any, is still
  live, then replaces it. Two mountains steps in a row peak at `2 * n² * 4` bytes.
- `droplet` (`n >= 4` and a grid exists) and `thermal` (`n >= 3` and a grid exists) each
  hold the `f32` grid plus one `n²` `f64` working copy. The copies do not overlap across
  steps. The droplet count does not change the allocation.
- A droplet or thermal step with no grid, or with `n` below that step's minimum, does not
  allocate. The step warning is `step_skipped`. `thermal_iterations` of 0 still counts the
  `f64` copy when the step runs; it does not add `step_skipped`.

A 4097 bake of mountains, one droplet and a thermal step is `4097² * 4 + 4097² * 8` bytes.
`ms` is the step's wall time in milliseconds. It is not a budget. Tests do not assert it.

The thermal move list (one record per cell steeper than `talus`) is allocated inside
`thermal_erode` when `thermal_iterations` is above zero, then freed before that function
returns. Its size depends on the heights. It is not part of the estimate or of
`peak_bytes`.

## Budget

`platform` is `"desktop"` (1 GiB, `2^30` bytes) or `"android"` (256 MiB, `256 * 2^20`
bytes), the spec 62 § 5.2 `RunLimits` classes. Omitted, the call uses this build's class
(Android when `target_os` is `android`, otherwise desktop). The caller cannot pass a byte
budget of its own.

`terrain.build_report` checks the estimate before it calls `synthetic_mountains`,
`droplet_erode` or `thermal_erode`. Above the budget it returns `limit_exceeded` and
allocates no heightfield. `data.limit` is `memory_bytes`. `data.estimate` and `data.budget`
are the byte counts.

## Parameters

`resolution` (2..=65535) and `steps` (1..=8 of `"mountains"`, `"droplet"`, `"thermal"`)
are required. Omitted values: `seed` 1, `world_width` 1000, `height_scale` 100, `droplets`
1, `max_steps` 8, `talus` 1e9, `amount` 0.5, `thermal_iterations` 0. The omitted droplet
count is 1, not the editor `ErosionParams` default of 40000. `droplets` is capped at 64,
`max_steps` at 128 and `thermal_iterations` at 4.

`world_width` must be finite and positive. `height_scale`, `talus`, `amount` and the
erosion rates must be finite. A bad value, a missing required field, or a value outside
a contract range is `F0002`. An unknown step id is `unknown_step`, with `data.step`.

## Tests

The 4097 check measures the peak with `regia_test_utils::alloc_counter::CountingAlloc`
installed as the test binary's global allocator, and
`regia_test_utils::alloc_counter::peak_bytes`. That counter records requested layout
sizes, not a field the estimate writes into the report. The estimate must be within 25
percent of that peak. The over-budget check is an 8193 mountains plan against the Android
class: the error is `limit_exceeded` and the measured peak stays under 1 MiB and under
one height grid.

`cargo test -p regia_terrain --test bake_report`

`cargo test -p regia_terrain --lib bake_report`

`cargo test -p regia_agent_world --lib terrain_bake`
