# Shoreline swash run-up and surf pass

The shallow-water swash solver and surf pass (`regia_terrain::water_body::swash`, `swash_gpu`,
ADR-16505) simulate waves running up a sloped beach, receding, forming breaking bores and rollers,
shedding drifting surf foam, flooding dug hollows, and exporting a wet-sand mask.

## Visual look system, not a deterministic simulation path

The swash solver is a **visual look system**, not a deterministic gameplay simulation path
(`det_math`, physics v2, netcode sim, or replay). The runtime solver runs in `f32` on the GPU
compute queue (`water_swash.wgsl`) with a matching `f32` CPU reference (`SwashSim`) used by unit
tests and analytic verification. Gameplay buoyancy and raycasts continue to query the
deterministic CPU `WaterBody` and `ShoreField` surface (`water.surface`, `water.raycast`).

## How it works

1. **Shallow-water solver (B1).** A staggered-grid Stelling & Duinmeijer (2003) scheme over a
   rectangular shore strip (default `256 × 48 m` at `0.25 m` cells = `1024 × 192`): upwinded
   face depths, momentum-conserving upwind advection, explicit Courant-limited pressure gradient,
   implicit Manning bottom friction (`n = 0.021`), short-wave convergence damping, and an
   offshore swell relaxation rim (`rim_width`, `rim_edges`).
2. **Surf pass (B2).** Runs once per frame after the shallow-water substeps without feeding back
   into solver mass conservation:
   - detects steep bore fronts and couples Rankine–Hugoniot bore celerity with McCowan's
     breaking index (`shore::BREAKING_INDEX = 0.78`, `breaking_index`),
   - redistributes bore jumps over a turbulent roller face (`front_profile`) and computes Sobel
     surface slopes,
   - advects and sheds surf foam (`density`, subsurface bubbles, suspended sand, climb line) and
     maintains dual-phase `2.4 s` drifting pattern coordinates (`SWASH_DRIFT_PERIOD`) with
     Jacobian strain relaxation.
3. **Run-up and exported wetness mask.** Water climbs and recedes along the beach slope. The
   solver exports an ECS resource `regia_terrain::SwashWetnessMask` carrying a live `Rg32Float`
   GPU texture (`[nx, nz]`, row-major `(x, z)`):
   - **Channel R (`.r`):** wetness in `0.0..=1.0`. Set to `1.0` whenever cell depth
     `h >= 0.0005 m` (`SWASH_WETNESS_THRESHOLD`), decaying when exposed to air by the nonlinear
     pore-emptying law over `wet_dry_seconds` (default `300 s`).
   - **Channel G (`.g`):** `last_wet_time_s` in simulation seconds (`-1.0` if never wet since
     reset).
   - **World mapping:** texel `(i, j)` covers the square cell centered at
     `x = origin[0] + (i + 0.5 - 0.5 * nx) * cell_size`,
     `z = origin[1] + (j + 0.5 - 0.5 * nz) * cell_size`. Shaders read it with `textureLoad`.
4. **Shore handover, four-edge fade, and uneven surf (ADR-16528).** Inside the strip footprint,
   the base water shader (`water_body.wgsl`) and swash render shader (`water_swash_draw.wgsl`)
   share an identical C2-continuous quintic fade weight (`SwashConfig::edge_fade`) that reaches
   `0.0` at all four strip borders and `1.0` in the interior. Base shore foam, breaker foam, and
   the static wet bank hand over smoothly to the swash solver so only one shoreline is visible and
   no strip rectangle appears from any angle. The offshore wave-maker superposes periodic,
   seedable oblique wave-group harmonics (`wave_variation`, `wave_seed`) so surf breaks unevenly
   along straight and curved shores. The solver advances one `step_seconds` step per drawn frame, on
   neither the render nor the simulation clock: under a `time_map` it does not slow down
   ([Two clocks](render-out.md)). Moving `origin` with an overlapping footprint shifts the GPU
   state cell-for-cell (`recenter`) without popping.
5. **Terrain edits and crater floods.** The solver reads bed heights through the
   `SwashBedSource` seam trait, implemented for `regia_terrain::TerrainMap` (mutated by
   `apply_crater` and `TerrainHeightPatches`) and `AnalyticBed`. Updating the bed
   (`sync_bed` / `WaterRenderer::sync_swash_bed`) preserves each cell's water column depth `h`, so
   digging a hole in dry sand adjacent to water creates zero water inside the hole and lets
   adjacent water flood in while conserving total volume.
6. **Bed source.** `SwashSettings::bed` says where the strip reads its bed heights:

   | `SwashBed` | Bed under the strip |
   |---|---|
   | `Terrain` (default) | The first `Terrain` entity, following its edits. Without one, a plain beach rising 8 % toward world +Z from the strip origin. |
   | `Slope { slope }` | A plain beach at height 0 on the strip origin, rising `slope` meters per meter toward world +Z. |
   | `Grid(SwashBedGrid)` | Heights the host sampled on a regular world-space grid, bilinear between samples; past the border the nearest border height holds. |
   | `Function` | Heights computed by a host closure (`SwashBed::function`). |

   A scene whose sand is a mesh has no `Terrain`, so it needs one of the last two:

   ```rust,wrap
   # use regia_terrain::{SwashBed, SwashBedGrid, SwashSettings};
   # let swash: &mut SwashSettings = todo!();
   # let heights: Vec<f32> = todo!();
   let grid = SwashBedGrid::new([-64.0, -24.0], [0.5, 0.5], [257, 97], heights)?;
   swash.set_bed(SwashBed::Grid(grid));
   ```

   `set_bed` bumps `SwashSettings::bed_revision`. A running strip then samples the new bed on the
   next frame and starts again from still sea level; turning it off and on is not needed. Call
   `refresh_bed` when the data behind a `Function` moved. With any source other than `Terrain`,
   terrain edits leave the strip's bed alone. `WaterRenderer::rebuild_swash_bed` does the same for
   code that drives the renderer without the plugin.

## Agent protocol methods

Add `regia_terrain::WaterPlugin` to insert `SwashSettings` (off by default) and `SwashWetnessMask`.

### `water.swash_enable`

Turns the swash solver and shoreline render pass on or off.

```text
water.swash_enable {"enabled": true, "reset": true, "paused": false}
```

- `enabled` (boolean, required): enable or disable the swash strip.
- `reset` (boolean, optional): reset water to still sea level on the next step.
- `paused` (boolean, optional): freeze stepping while keeping the current sheet drawn.

Returns `{ before, enabled, paused, generation, reset_requested, bed, bed_revision, config }`.

### `water.swash_set_strip`

Configures the shore strip geometry and solver parameters. Every field is validated before any
change is applied; changing configuration bumps `generation` and rebuilds the GPU strip.

```text
water.swash_set_strip {"origin": [0.0, 0.0], "strip_size": [256.0, 48.0], "cell_size": 0.25, "wave_amplitude": 0.35, "wave_period": 7.0, "breaking_index": 0.78, "enabled": true}
```

- `origin`: `[x, z]` world center in meters.
- `strip_size`: `[length_x, width_z]` in meters (`1..=4096`).
- `cell_size`: square cell spacing in meters (`0.05..=4.0`); resulting grid must fit within
  `2048 × 2048`.
- `yaw`: rotation angle around world Y in radians (`0.0` = axis-aligned).
- `edge_margin`: `[along_x, cross_z]` fade margins in meters (`0..=2048`, default `[20.0, 8.0]`)
  over which swash depth, foam, and wetness blend smoothly to base water at all four strip edges.
- `sea_level`: still-water sea level in meters (default `0.0`).
- `manning`: Manning bottom-roughness coefficient (`0..=0.5`, default `0.021`).
- `calm`: short-wave convergence viscosity in `m²/s` (`0..=1.0`, default `0.06`).
- `rim_width`: offshore relaxation rim width in meters (`0..=512`, default `6.0`).
- `rim_edges`: bitmask of forced offshore borders (`1 = -X`, `2 = +X`, `4 = -Z`, `8 = +Z`;
  `0..=15`, default `4`).
- `foam_gain`: surf foam production multiplier (`0..=8`, default `1.25`).
- `foam_life`: surf foam decay timescale in seconds (`0.25..=120`, default `5.0`).
- `wet_dry_seconds`: exposed wet-sand mask drying timescale in seconds (`1..=3600`, default `300`).
- `wave_amplitude`: incident offshore swell amplitude in meters (`0..=10`, default `0.35`).
- `wave_period`: incident offshore swell period in seconds (`0.5..=60`, default `7.0`).
- `wave_dir`: horizontal incident wave direction `[dx, dz]` (non-zero, normalized).
- `wave_variation`: along-shore periodic directional/phase wave-maker variation in `0..=1`
  (default `0.45`; `0.0` gives a uniform plane wave).
- `wave_seed`: deterministic `u32` seed for along-shore wave-maker phases and harmonics (default
  `1`).
- `breaking_index`: McCowan height-to-depth breaking index (`0.2..=2.0`, default `0.78`).
- `align_to_shore` (boolean, optional): when `true`, aligns `yaw`, `wave_dir`, and `rim_edges`
  along the local shoreward normal of the scene's first `WaterShore` `ShoreField` at `origin`.
- `bed` (object, optional): bed source. Setting it, even to the current source, bumps
  `bed_revision` and restarts the strip's water from still sea level. One of
  - `{"source": "terrain"}`: the default,
  - `{"source": "slope", "slope": 0.05}`: a plain beach,
  - `{"source": "grid", "origin": [x, z], "spacing": [dx, dz], "size": [nx, nz], "heights": [...]}`:
    `nx * nz` row-major world heights in meters (`x` fastest) with sample `(0, 0)` at `origin`;
    `2..=4096` samples per side, spacing `0.001..=10000` meters.

  A `function` source can be reported but only host code can set it.
- `enabled` (boolean, optional): enable toggle applied alongside the strip update.
- `reset` (boolean, optional): schedule a reset to still sea level after reconfiguring.

```text
water.swash_set_strip {"bed": {"source": "grid", "origin": [-8.0, -4.0], "spacing": [16.0, 8.0], "size": [2, 2], "heights": [-1.0, -1.0, 0.5, 0.75]}}
```

Returns `{ before, enabled, generation, grid_size, bed, bed_revision, config }`. `bed` names the source and
its parameters; a grid's heights are not echoed.

### `water.swash_stats`

Reports strip configuration, exported wetness mask descriptor, and live solver statistics. Works
even without `WaterPlugin` (`plugin: false`).

```text
water.swash_stats {"readback": false}
```

- `readback` (boolean, optional, default `false`): when `true` and the GPU swash strip is active,
  reads back live `water_volume_m3`, `max_depth_m`, `max_speed_m_s`, `wet_cells`, `damp_cells`,
  `max_foam`, `mean_foam`, and `bore_cells` from the GPU (blocks until the GPU completes).

Returns `{ plugin, renderer, enabled, paused, generation, deterministic_sim_path, bed, bed_revision, config, wetness_mask, stats }`.

## Error codes

| Code | Meaning |
|---|---|
| `F0002` | Invalid parameter type, non-finite value, out-of-range strip/solver field, zero `wave_dir`, grid exceeding `2048 × 2048`, or a `bed` with an unknown source, a missing field or unusable samples. |
| `F0003` | `water.swash_enable` or `water.swash_set_strip` called without `WaterPlugin` (`SwashSettings`). |
| `F0001` | GPU readback or reply serialization failure on `water.swash_stats { readback: true }`. |
