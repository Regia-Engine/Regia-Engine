# Terrain erosion maps

Erosion changes the heights of a terrain and saves where water ran and where material moved as
mask images that rules read. There are two ways to run it:

- **On the open terrain, in the editor:** [`editor.terrain_erode`](#erode-the-open-terrain) runs
  water and slope settling together, as a job you can cancel and undo, and gives seven maps.
- **On a synthetic heightfield, without an editor:** `terrain.erode_grid` and
  `terrain.erode_thermal_aniso` run one pass and save three maps.

## Erode the open terrain

Available in the editor. The design is spec 82 § 16 and ADR-16079.

```json
{"method":"editor.terrain_erode","params":{"preset":"river_carving","settings":{"seed":7,"water_level":4.0}}}
```

The reply is `{"job":"terrain_erosion:1","state":"running"}`. The run works on a copy of the
terrain, so the editor stays usable. Wait for the end with
`play.wait_until {"condition":{"events_contain":{"kind":"terrain_erosion","contains":"terrain_erosion:1 done"}}}`,
then read the result:

```json
{"method":"editor.terrain_erosion_status","params":{"job":"terrain_erosion:1"}}
```

`editor.cancel_job {"id":"terrain_erosion:1"}` stops the run and leaves the terrain as it was.

`entity` names the terrain, for `editor.terrain_erode`, `editor.terrain_erosion_maps` and
`editor.terrain_erosion_save`. The default is the selected terrain, else the first one.

A finished run is **one undo step**. It holds the new heights and the new maps, so undo also brings
back the maps that belong to the earlier heights. On a terrain with edit layers the change goes
into the active layer. If the simulated ground was edited while the job ran, the job fails with
`terrain_erosion_changed` and changes nothing.

### Presets

| Preset | What it does |
| --- | --- |
| `light_weathering` (default) | softens fresh sculpting: small gullies and a little scree |
| `river_carving` | more rain on high ground; cuts channels from the ridges and fills valley floors |
| `sand_settle` | lets sand slide until no slope is steeper than 33°, with a light rain for the wetness map |

`settings` changes single values of the preset:

| Setting | Meaning | Range |
| --- | --- | --- |
| `iterations` | water steps; 0 runs the settling only | 0..=10000 |
| `dt` | time step of the water, s | above 0 |
| `rain` | rain per step, m of water | 0 or more |
| `rain_pattern` | `uniform`, `patches` (showers) or `highland` (more on high ground); all average the same amount | |
| `rain_scale_m` | patch size, m; only with `patches` | above 0 |
| `rain_jitter` | random variation of the rain | 0..=1 |
| `evaporate` | share of the water lost each step | 0..=1 |
| `capacity` | how much sediment moving water carries | 0 or more |
| `min_tilt` | smallest slope sine the capacity uses | 0..=1 |
| `channel_depth_m` | water depth that carries the full load; shallower water carries in proportion, so cutting gathers in channels; 0 lets a thin sheet cut as hard | 0 or more |
| `erode_rate`, `deposit_rate` | share of the missing or excess sediment dissolved or laid down each step | 0..=1 |
| `talus_deg` | steepest stable slope, degrees | above 0, at most 85 |
| `layer_talus_deg` | the same per terrain layer, as a list; `null` uses `talus_deg` | at most 8 entries |
| `settle_every` | one settling sweep after this many water steps; 0 settles only at the end | |
| `settle_sweeps` | most settling sweeps at the end | 0..=20000 |
| `settle_tolerance_m` | how far above its stable height step a slope may stay, m | above 0 |
| `water_level` | height of a still sea or lake, world Y; `null` for none | default the terrain's water plane |
| `wet_reach_m` | distance over which wet ground dries out away from water | above 0 |
| `wet_rise_m` | height above the water at which the ground is dry | above 0 |
| `seed` | seed of the rain | |

`layer_angles: true` fills `layer_talus_deg` from the layer names. The angles are 33° for sand, 38°
for gravel and scree, 42° for soil and grass, 45° for damp sand and 65° for rock and cliffs. Entries
in `layer_talus_deg` win over them. The strongest layer at each sample decides its angle.

### Regions

- `rect` `[column, row, width, height]` limits the change to a rectangle, in samples.
- `padding` (default 32) is the border around it that is simulated but not written, so water and
  slopes from outside reach the region.
- `feather` fades the change in from the region's edge. Sides on the terrain's own edge do not fade.
- `use_mask` (default `true`) scales the change by the terrain's region mask
  (`editor.terrain_mask`). Without `rect`, the mask's bounds are the region.

A region run replaces the maps only inside the region. Outside it the maps of earlier runs stay.

Each slope limit applies to the simulated ground before the mask and the fade. Where the change is
scaled down, a slope can stay steeper than its talus angle.

### The result

`editor.terrain_erosion_status` answers the run with every setting, plus:

- `changed`: samples whose height changed;
- `water_steps`, `settle_sweeps`: steps taken;
- `settled`: `false` when the sweep limit came before every slope was stable. `max_excess_m` is the
  largest height step left above the limit. Raise `settle_sweeps` or run again;
- `height_sum_before`, `height_sum_after`: sums over the simulated window, equal up to rounding
  when no water level takes sediment in or gives it back;
- `dissolved`, `deposited`: the sediment budget;
- `duration_ms`, `maps`.

### The seven maps

| Id | What it holds | Unit | Curve |
| --- | --- | --- | --- |
| `flow` | where water ran: the volume that passed through; contributing area without water steps | `m3` or `samples` | `square` |
| `wetness` | how wet the ground is: 1 in pools, deep channels and under the water level, 0 when dry | `ratio` | `linear` |
| `deposit` | sediment laid down by water | `m` | `linear` |
| `wear` | ground removed by water | `m` | `linear` |
| `talus` | sand and scree that came to rest after sliding | `m` | `linear` |
| `slope_failure` | ground that slid away | `m` | `linear` |
| `loose` | everything laid down less everything removed, never below 0 | `m` | `linear` |

The ids are stable, so rules can name a map by id. `deposit - wear + talus - slope_failure` is the
height change of the simulation at each sample.

`wetness` is absolute: a mask value of 65535 is always 1. Use it to darken sand near water. It
falls to 0 over `wet_reach_m` along the ground and over `wet_rise_m` of height, so a flat beach has
a wide damp band and a bank a narrow one. The other maps are scaled by their largest value, which
the replies give as `scale`.

```json
{"method":"editor.terrain_erosion_maps","params":{"maps":["flow","wetness"]}}
```

The reply has `size` and, for each map, `id`, `unit`, `curve`, `scale`, `min`, `max`, `mean`,
`p50`, `p95` and `coverage` (the share of samples above 1 % of the largest value).

```json
{"method":"editor.terrain_erosion_save","params":{"dir":"assets/masks/erosion","maps":["wetness","loose"]}}
```

This writes `assets/masks/erosion/wetness.png` and `assets/masks/erosion/loose.png` in the format
under [The maps](#the-maps), and answers `files` with the `path`, `size`, `scale`, `unit`, `curve`
and `bytes` of each. Maps stay in memory until the editor closes. Save the ones a level needs.

### In the Terrain panel

The **Erosion** section has the preset, the main settings, **Erode**, a progress bar with
**Cancel erosion**, a preview of each map and **Save masks**. *Only the region rectangle* uses the
rectangle under Terrain region.

### Limits

A run may use an estimated 4 GiB, which covers about 7700 × 7700 samples at once. Larger terrains need
`rect`. Cells must be square to within 1 %. The settling needs more sweeps on finer grids and
taller slopes, so a large terrain can end with `settled: false`, with any preset.

The edge of the simulated ground is closed: without a `water_level`, water that reaches it stands
there, and `wetness` and `deposit` show a band along it. `wetness` marks standing and deep water. Use
`flow` to find the thin channels on a slope.

`river_carving` takes the longest, in proportion to the sample count. Try settings in a `rect` first.

### Errors of the editor methods

- `invalid_params`: a setting out of range (the message names it), an unknown preset or map id.
- `terrain_erosion_busy`: an erosion job is running.
- `terrain_erosion_no_terrain`: no such terrain in the open level.
- `terrain_erosion_refused`: a brush stroke is under way, the active edit layer is locked or
  hidden, or the cells are not square.
- `terrain_erosion_changed`: the terrain changed while the job ran (in the job's error).
- `terrain_erosion_failed`: the run could not start or finish, or a mask could not be written.
- `terrain_erosion_not_found`: no erosion job with that id.
- `terrain_erosion_no_maps`: the terrain was not eroded in this session.

## Erode a synthetic heightfield

`terrain.erode_grid` and `terrain.erode_thermal_aniso` run one erosion pass on the synthetic
heightfield that `terrain.build_report` builds. Each saves three maps as 16-bit grayscale mask
PNGs inside the project:

- `flow`: where water ran;
- `deposit`: where material was laid down;
- `wear`: where material was removed.

The returned asset paths are the names that the biome `Mask(asset, channel, min[, max])` filter
and the procgen `in.mask` node read. Both methods are heavy and mutating, and they need the
`assets` permission. The procgen nodes of the same names run the same passes on a graph's
`Ground` item (see [Procgen nodes](#procgen-nodes)). The design is ADR-15404.

```json
{"method":"terrain.erode_grid","params":{"resolution":65,"iterations":20,"seed":4,"out_dir":"terrain/erosion","name":"valley"}}
```

```json
{"method":"terrain.erode_thermal_aniso","params":{"resolution":65,"iterations":20,"dip":[1.0,0.0],"talus_dip":0.4,"talus_scarp":1.5}}
```

Both immediately return a job id such as `{"job":"erosion:1"}`. Poll
`agent.job_status {"job":"erosion:1"}` until `state` is `"done"` or `"failed"`.
Only one erosion job runs at a time in a host world. These jobs cannot be canceled.
The completed job's `result` contains:

```json
{"maps":[{"map":"flow","asset":"terrain/erosion/valley_flow.png","width":65,"height":65,"scale":0.82,"curve":"square","content_hash":"…"},
         {"map":"deposit","asset":"terrain/erosion/valley_deposit.png","width":65,"height":65,"scale":0.013,"curve":"linear","content_hash":"…"},
         {"map":"wear","asset":"terrain/erosion/valley_wear.png","width":65,"height":65,"scale":0.021,"curve":"linear","content_hash":"…"}],
 "report":{"seed":4,"resolution":65,"platform":"desktop","budget_bytes":1073741824,
           "steps":[{"id":"grid_hydraulic","ms":3,"peak_bytes":236600,"warnings":[]}],
           "totals":{"steps":1,"ms":3,"peak_bytes":236600,"warnings":[]}}}
```

`report` uses the [terrain build report](terrain-build-report.md) layout. The step id is
`grid_hydraulic` or `thermal_aniso`. `resolution` is the longer side of the grid. The report seed identifies the synthetic
source terrain, including for the thermal pass, which draws no random numbers itself. `content_hash` is the BLAKE3 hash of the PNG
bytes. The same parameters give the same bytes on every run and on every thread count.

## The maps

| Map | Grid hydraulic pass | Anisotropic thermal pass | Curve |
| --- | --- | --- | --- |
| `flow` | water volume present after transport × time step, summed over every iteration (m³·s) | steepest-descent contributing area of the final heights, in samples | `square` |
| `deposit` | meters of height laid down, summed | meters of height laid down, summed | `linear` |
| `wear` | meters of height removed, summed | meters of height removed, summed | `linear` |

A PNG sample is `round(65535 · f(value / scale))`. `f` is the identity for `linear` and the square
for `square`. `scale` is the map's largest value, so the brightest texel is 65535. An all-zero
map has `scale` 0 and every sample 0. The squared response separates concentrated channels from diffuse sheet water. To get physical
flow units back, take the square root of normalized intensity and multiply by `scale`.

The mask reader refuses images larger than 4096 × 4096. While a map's longer side is above 4096,
it is halved with a [1, 2, 1] tent filter, so a 4097² run writes 2049² masks. `width` and `height`
are the saved size.

## Volume, determinism and memory

Both passes conserve volume up to rounding. A result outside the finite `f32` range is refused
before any height is written back. Terrain plus suspended sediment is held in `f64` and
moved cell to cell, never created. Sediment still suspended after the last iteration is laid down
where it is.

The work is split into row bands on worker threads. Each band reads only the state the previous
sub-step finished and writes only its own rows. Rain jitter draws from a `regia_core::math::Rng`
stream per row and iteration. The output therefore does not depend on how many threads run.

Before anything is allocated, the call estimates peak memory for the platform class: 56 bytes per
sample for the grid pass and 29 bytes per sample for the thermal pass, source grid included.
`platform` is `"desktop"` (1 GiB) or `"android"` (256 MiB). If omitted, it is this build's class.
Above the budget the call returns `limit_exceeded` (`data.limit` = `memory_bytes`, plus
`data.estimate` and `data.budget`), allocates no heightfield and writes no file. A desktop 4097²
grid pass fits. On Android it is refused.

## Parameters

Both methods:

- `resolution` (required, 3..=65535): side of the square synthetic heightfield.
- `seed` (default 1), `world_width` (default 1000 m, finite and positive) and `height_scale`
  (default 100 m): passed to `synthetic_mountains`. The sample spacing is
  `world_width / (resolution - 1)`; each virtual pipe has cross-section equal to the sample area.
- `platform`: `"desktop"` or `"android"`.
- `out_dir` (default `terrain/erosion`): project-relative directory. It is created if missing.
- `name`: file name stem, made of ASCII letters, digits, `_` or `-`. The default is `grid` or
  `thermal_aniso`. The files are `{out_dir}/{name}_flow.png`, `{name}_deposit.png` and
  `{name}_wear.png`. Existing files are replaced.
- `iterations` (1..=10000).

`terrain.erode_grid`:

- `iterations` default 200;
- `dt` default 0.05 s;
- `rain` default 0.01 m of water per cell per iteration;
- `rain_jitter` default 0.5, the per-cell spread in `0..=1`;
- `capacity` default 0.1;
- `min_tilt` default 0.05: the smallest slope sine the capacity uses, so flat water still carries
  sediment;
- `erode_rate` and `deposit_rate` default 0.1 each, in `0..=1`;
- `evaporate` default 0.02, in `0..=1`.

The seed also drives rain jitter.

`terrain.erode_thermal_aniso`:

- `dip` default `[1, 0]`: strata dip direction in the XZ plane, any nonzero length. `[0, 0]` makes
  both directions use the mean talus.
- `talus_dip` default 0.6 and `talus_scarp` default 1.2: steepest stable height step, in meters
  per sample, for material moving down the dip and against it.
- `amount` default 0.5: fraction of the excess moved per sweep, in `0..=1`.
- `iterations` default 50: number of sweeps. The pass stops early when nothing moves.

The talus values encode angles as height differences, matching `thermal_erode`. For an angle
`angle_rad` from horizontal and sample spacing `cell_m`, use
`cell_m * regia_core::math::det_tan(angle_rad)`. For the agent methods,
`cell_m = world_width / (resolution - 1)`.

Material moves to the four neighbors (±X, ±Z). Each direction's talus is a linear blend of the two
values, weighted by that direction's dot product with the unit dip: `talus_dip` straight down the
dip, `talus_scarp` straight against it, and their mean across it. With `talus_dip` equal to `talus_scarp`, the pass is `thermal_erode` within rounding.

## Errors

- `F0002`: a missing `resolution`, a non-finite float, a bad `name`, a `dip` that is not two
  numbers, or a value outside a contract range.
- `path_outside_project` (`F0002` with `data.reason`, and `data.path_reason` naming the rule):
  `out_dir` leaves the project.
- `golden_path_denied` (in `data.reason`): `out_dir` is a golden-image directory.
- `limit_exceeded`: the estimate is above the platform budget.
- `erosion_busy`: another erosion job is still running. Poll its status before starting another.
- `erosion_spawn_failed`: the worker thread could not start (reported in job status).
- `erosion_failed`: validation of generated data failed in the worker (reported in job status).
- `erosion_write_failed`: a PNG could not be written (reported in job status). The message names the file. Each file is
  written to a temporary name and then renamed, so a reader never sees a half-written mask.

The paths are checked before any erosion work, so a bad path costs nothing.

## Procgen nodes

`terrain.erode_grid` and `terrain.erode_thermal_aniso` are also bake-only procgen nodes in the
terrain family. They are uncached and world-mutating, like the other terrain edit operators.

- **Input:** `ground` (Ground).
- **Outputs:**
  - `out`: the eroded Ground. Chain it into later terrain operators.
  - `flow`, `deposit` and `wear`: mask items on the same texel grid as `terrain.slope_mask`.

Each run records one terrain edit with the changed samples. Coefficient names match the agent
parameters. Nodes allow 1..=100000 iterations; agent methods allow 1..=10000:

- `terrain.erode_grid`: `seed` is added to the node seed.
- `terrain.erode_thermal_aniso`: the dip is `dip_deg`, in degrees from +X toward +Z.

The cell size comes from the ground's grid frame (its X spacing). The grid may be rectangular. In
a tiled bake, the pass runs on the tile's ground including its halo, and samples outside the tile
keep their original heights, like every terrain edit operator. Volume is conserved per run, not
across a tile seam. The nodes use the
smaller of the run's memory budget and the desktop cap. The check runs before cloning the
source and includes the retained input, solver buffers, edit records and output masks.
Above it they fail with `limit_exceeded`. Other bad settings fail with
`op_bad_param`. The usual terrain-edit refusals apply: `terrain_edits_not_allowed` when the run
does not allow terrain edits, and `flatten_runtime_forbidden` at runtime.
