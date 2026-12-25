# Terrain operators: terraces, craters, pads, domain warp and noise

Five heightfield operators reshape terrain from a few numbers instead of brush strokes:

| Operator | What it does |
|---|---|
| `terrace` | Cuts the ground into flat treads `step_height_m` apart with smooth risers; noise shifts where each riser falls (`width_jitter`) and lets patches slump back to the original slope (`collapse`). |
| `crater` | Adds an impact crater: a bowl from `-depth_m` at the center to `+rim_height_m` at the rim crest, an ejecta blanket falling off as `r^-ejecta_falloff` to zero at `ejecta_extent` radii, and an optional central peak. It follows the ground's slope. |
| `flatten_pad` | Levels a circle or a turned rectangle (a build pocket, a landing pad, a resource site) to one height and feathers it into the ground over `feather_m` meters. Every sample inside the footprint gets exactly the pad height. |
| `domain_warp` | Moves heights sideways by up to `strength_m` along two smooth noise fields, so straight ridges and valleys meander. Heights keep their values, so the range never grows. |
| `noise` | Adds fBm (`-amplitude..amplitude`) or ridged noise (`0..amplitude`, sharp crests) with an optional grain: features `anisotropy` times longer along `grain_angle_deg`. |

They run in three places:

- **On the agent protocol:** `terrain.apply_operator` runs one operator over the live terrain and queues
  the change through the runtime height-patch queue (`terrain.patch_heights`), so the drawn terrain, the
  CPU map, physics and navigation all see it.
- **In procgen bakes:** the nodes `terrain.terrace`, `terrain.crater`, `terrain.flatten_pad`,
  `terrain.domain_warp` and `terrain.noise` record terrain edits, like `terrain.flatten_road`.
- **In Rust:** `regia_terrain::ops` (pure functions over a height slice and a `GridFrame`).

Angles are degrees from +X toward +Z. Centers are world `[x, z]` meters. Noise is a function of the
world position worked out from the full-terrain sample index, so a window of a map, or a tile of a
tiled bake, gives a shared sample the same bits. Results are the same on every platform: the few
transcendentals go through `regia_core::math::detmath`.

## `terrain.apply_operator`

```json
{"method":"terrain.apply_operator","params":{
  "op":"flatten_pad",
  "params":{"center":[120.0,-40.0],"shape":{"circle":{"radius_m":18.7}},"feather_m":20.0},
  "dry_run":true}}
```

| Param | Meaning |
|---|---|
| `op` | `terrace`, `crater`, `flatten_pad`, `domain_warp` or `noise` (required). |
| `params` | The operator's settings (below); a missing setting takes its default. |
| `rect` | `[col0, row0, col1, row1)` sample window to run over; default the whole map. At least 2 × 2 samples. A crater or pad is still placed by world center; samples outside the window are not changed. |
| `dry_run` | `true` reports the change and queues nothing. |

The answer (the same call without `dry_run`):

```json
terrain.apply_operator {"op":"flatten_pad","params":{"center":[120.0,-40.0],"shape":{"circle":{"radius_m":18.7}},"feather_m":20.0}}
→ {"op":"flatten_pad","rect":[0,0,1025,1025],"changed":[540,438,580,478],
 "changed_samples":1240,"min_delta_m":-3.91,"max_delta_m":2.06,
 "dry_run":false,"patches":[7],"queue":{"queued_patches":1,"...":"..."}}
```

`changed` is the sample rectangle that differs (full-map indices), `null` when nothing changed. The
patches are applied a budget of samples per frame; `wait_until` `terrain.get`'s `patches.completed`
reaches the last id in `patches`. Heights are quantized to the map's 16-bit grid when they land, as for
every runtime patch. The method acts on the terrain with the lowest entity id.

### Settings

`terrace`:

| Setting | Default | Meaning |
|---|---|---|
| `step_height_m` | 6.0 | Vertical spacing of the treads (> 0). |
| `base_m` | 0.0 | Treads sit at `base_m + k * step_height_m`. |
| `width_jitter` | 0.3 | 0 to 1: how far noise shifts each riser, as a fraction of a step. Treads stay at their levels. |
| `jitter_wavelength_m` | 150.0 | Wavelength of the jitter noise. |
| `edge_sharpness` | 0.8 | 0 leaves the ground unchanged; 1 gives near-vertical risers and exactly flat treads. |
| `collapse` | 0.0 | 0 to 1: about this share of the area slumps back to the original slope (1 restores everything). |
| `collapse_wavelength_m` | 120.0 | Size of the slumped patches. |
| `seed` | 0 | Seed of the jitter and collapse noise. |

`crater`: `center` (`[0, 0]`), `radius_m` (50, the rim crest), `depth_m` (8), `rim_height_m` (2),
`ejecta_falloff` (2.5), `ejecta_extent` (2.5 radii, > 1), `central_peak_m` (0, off),
`central_peak_radius_frac` (0.12 of the radius).

`flatten_pad`: `center` (`[0, 0]`), `shape` (`{"circle": {"radius_m": 20}}` or
`{"rect": {"size_m": [along, across], "rotation_deg": 0}}`, full sizes), `height_m` (omit for the mean
of the ground inside the footprint), `feather_m` (20; 0 is a hard edge).

`domain_warp`: `strength_m` (40, the largest displacement; 0 changes nothing), `wavelength_m` (300),
`octaves` (3), `seed` (0). Reads near the window edge clamp to it: give a window `strength_m` of margin.

`noise`: `kind` (`fbm` or `ridged`), `amplitude_m` (20), `wavelength_m` (400, the first octave),
`octaves` (5, 1 to 16), `lacunarity` (2), `gain` (0.5), `grain_angle_deg` (0), `anisotropy` (1, ≥ 1),
`sharpness` (ridged only, 2), `seed` (0).

### Error codes

| Code | When |
|---|---|
| `op_unknown` | `op` names no operator. |
| `op_bad_param` | A setting is out of range or of the wrong type; the message names it. |
| `op_bad_grid` | `rect` is not a window of at least 2 × 2 samples inside the map. |
| `op_non_finite` | A terrain height is not finite. |
| `op_pad_empty` | A `flatten_pad` without `height_m` covers no sample of the window. |
| `patch_no_target`, `patch_queue_full` | From the height-patch queue ([terrain runtime](terrain-runtime.md)). |
| `F0003` | No terrain, or no `TerrainHeightPatches` resource (add `TerrainPlugin`). |

## Procgen nodes

All five are bake-only terrain edits (spec 64 § 7.3): they need a `Baked` generator with
`allow_terrain_edits` and `[procgen] terrain_edits` in the project, or they fail with
`terrain_edits_not_allowed` / `flatten_runtime_forbidden`. Each takes the `ground` pin (a `Ground` item
from `in.ground`) and outputs the changed ground, so they chain:

```
in.ground → terrain.domain_warp → terrain.terrace → terrain.flatten_pad (in: pad points) → graph.output
```

Each node records one terrain edit holding the samples it changed and their heights before it.
Applied in node order they give the final ground; clearing the generator unwinds them in reverse,
bit for bit. A second bake with the same inputs is the same bake.

| Node | Pins | Notes |
|---|---|---|
| `terrain.terrace` | `ground` → `out` | Settings as above; `seed` is added to the node seed. |
| `terrain.domain_warp` | `ground` → `out` | Reads `strength_m` away: in a tiled bake it extends the halo. |
| `terrain.noise` | `ground` → `out` | `kind` `fbm` or `ridged`. |
| `terrain.crater` | `in` (points), `ground` → `out` | One crater per point at its XZ; `radius_m` times the point's `scale.x`. |
| `terrain.flatten_pad` | `in` (points), `ground` → `out` | One pad per point. `shape` `circle` (`radius_m` times `scale.x`) or `rect` (`length_m` along the point's yaw plus `rotation_deg`, `width_m` across). `height`: `mean` (ground inside), `point` (the point's y) or `fixed` (`height_m`). A pad that covers no captured sample is skipped with the warning `pad_empty`. Its mean height reads the whole pad, so it extends a tiled bake's halo. |

In a tiled bake each node records only the samples its cell owns; noise and terrace agree across cell
edges because they depend on world position only.

## From a partner game's terrain tools

These operators replace `tools/terrain/terrain_features.py` (terrace, crater, flatten pad, domain warp
and noise) and `tools/terrain/terrain_noise.py`. Their test cases are ported as
`crates/regia_terrain/tests/terrain_ops.rs`. Differences:

- The resource-pad radius constant is not built in: pass the radius (a partner game's standard is 18.7 m).
- `collapse` is a pointwise noise threshold (the same in every tile) instead of a rank over the whole
  grid, so it is an approximate area share.
- Grids are placed by world position and may be any size up to 8193 × 8193 samples.
- The noise uses the value-noise lattice of `terrain_features.py`; the gradient noise of
  `terrain_noise.py` is not ported (the same use, other bits).

## Carving: channels, fjords, grooves and open pits (row C-19)

Four more operators cut terrain along lines and inside outlines (ADR-8515). They only remove
ground, except a haul ramp's fill embankments.

| Operator | What it does |
|---|---|
| `carve_channel` | A flat-floored channel along a polyline. The floor lies `depth_m` below the ground sampled along the line and, with `downhill_only`, never rises from the first point to the last. Banks rise at `bank_slope_deg`. `islands` teardrop islands (blunt nose upstream) are left standing at the original ground. |
| `carve_fjord` | A U-shaped valley along a polyline: a flat floor at `floor_height_m` across `floor_width_m`, a parabolic fillet `fillet_m` long, then straight walls at `wall_slope_deg`. |
| `grooves` | Parallel smoothstep grooves `spacing_m` apart and `depth_m` deep running along `angle_deg` (glacial striations, plough lines), with optional meander (`wobble_m`), per-groove depth variation and a crossing second set (`cross`). The deeper cut wins. |
| `open_pit` | A terraced mine inside a closed `outline`: faces at `face_angle_deg` dropping `bench_height_m`, flat benches `bench_width_m` wide, a flat floor `benches × bench_height_m` below the rim; haul ramps spiral down the walls at exactly `ramp_grade_pct` along their centerlines; optional talus slumps; gallery portal points at the foot of every face. |

In `terrain.apply_operator`:

```json
{"method":"terrain.apply_operator","params":{"op":"open_pit","params":{
  "outline":[[-110,-60],[20,-60],[20,60],[-110,60]],
  "bench_height_m":5,"bench_width_m":8,"benches":2,
  "ramp_width_m":6,"ramp_grade_pct":10,"ramps":1,"seed":1}}}
```

`open_pit` also answers `pit`: `rim_level_m`, `floor_level_m`, `benches`, `ramps` (`index`,
`length_m`, `max_grade`, `grade_limit`, `start` `[x, z, y]`), `portals` (`bench_index`, `position`,
`elevation_m`, `tunnel_direction`), `slumps` and `warnings` (a ramp turn tighter than its width, two
ramps closer than one width, a slump that found no room).

### Settings

`carve_channel`: `polyline` (`[[x, z], …]`, flow order, required), `width_m` (20, floor width),
`depth_m` (5), `bank_slope_deg` (30, 0 to 90 exclusive), `downhill_only` (true), `islands` (0, up to
64), `island_length_m` (default 4 × width), `island_width_m` (default 0.4 × width), `seed` (0).

`carve_fjord`: `polyline` (required), `floor_height_m` (0, absolute), `floor_width_m` (40),
`wall_slope_deg` (65), `fillet_m` (default `floor_width_m / 4`).

`grooves`: `spacing_m` (40), `depth_m` (3), `angle_deg` (0), `width_frac` (0.3, of the spacing),
`wobble_m` (0), `depth_variation` (0.2, 0 to 1), `cross` (`null`, or `{spacing_m, depth_m,
angle_deg, width_frac}`), `seed` (0).

`open_pit`: `outline` (3 to 16384 points, closed, required), `bench_height_m` (12), `bench_width_m`
(20), `face_angle_deg` (62, 20 to 85), `benches` (4, 1 to 64), `ramp_width_m` (14), `ramp_grade_pct`
(10, 0.5 to 40), `ramps` (1, up to 8), `slumps` (0, up to 32), `slump_radius_m` (default twice the
bench pitch), `slump_repose_deg` (35), `portals_per_bench` (2), `rim_level_m` (default the mean ground
on a two-cell ring just outside the outline), `clockwise` (default: the seed picks), `seed` (0).

More codes: `op_outline_leaves_grid` (an outline point is outside the map or `rect`) and
`op_pit_too_small` (the outline cannot hold its benches; the message gives the deepest inset and the
inset the benches need).

## `terrain.analyze`

Reads the terrain (or a `rect` window) without changing it:

| `kind` | Answer |
|---|---|
| `slope` | `slope_deg` `{min, max, mean}` from central differences, `samples_over` and `share_over` the `max_slope_deg` limit (default 30). |
| `curvature` | `curvature_per_m` `{min, max, mean}` of `−∇²h`: positive on crests, negative in gullies. |
| `max_slope` | `max_slope_deg`: the steepest step between any two 8-connected neighbors. |
| `components` | Regions where every neighbor step is at most `max_slope` rise over run (default 0.25): `count` and the `largest` (label, samples); with `start` and `goal`, `connected`. |
| `path` | The shortest route from `start` to `goal` (`[x, z]`, snapped to the nearest sample) over samples no steeper than `max_slope_deg`, 8-connected, never cutting a corner: `connected`, `length_m` (`null` when not connected), `reason`, `path` (up to 4096 points). |

```json
{"method":"terrain.analyze","params":{"kind":"path","start":[-100,-20],"goal":[20,30],"max_slope_deg":30}}
```

Codes: `op_unknown` (no such `kind`), `op_bad_param` (a missing or bad `start`, `goal` or limit),
`op_bad_grid`, `op_non_finite`, `F0003` (no terrain).

## `gen.visual_clamp`

Keeps a fine visual heightfield within a limit of a coarse simulation heightfield, so units are never
drawn floating above or sunk into the ground they drive on. `visual` and `sim` are
[`gen.heightfield` recipes](gen-textures.md) over the same centered square (for example 129 samples at
1.25 m and 33 at 5 m):

```json
{"method":"gen.visual_clamp","params":{
  "visual":{"width":129,"height":129,"spacing":1.25,"ops":[{"noise":{"noise":{"kind":"value","seed":3,"octaves":4},"amplitude":3,"base":-1.5}}]},
  "sim":{"width":33,"height":33,"spacing":5.0},
  "params":{"limit_m":0.235}}}
```

Steps: the simulation surface is sampled bilinearly at every visual sample; ground whose rise is
below `drive_max_rise` (4.0) is driveable. The detail (visual minus simulation) is optionally
low-passed (`sigma_texels`), then capped: `drive_cap_m` (0.18) on driveable ground, growing by
`cap_ramp_m` (0.10) per texel beyond `cap_ramp_start_texels` (3) from it, to at most `cliff_cap_m`
(1.95). Then every drawn triangle of a quad touching driveable ground (both diagonals) is checked at
its centroid; vertices of triangles off by more than `limit_m` (0.235) move against the error, for up
to `passes` (80) passes. With `quantum_m` (for example 1/32) heights are rounded inside the loop,
offset by `quantum_offset_m`, so a stored 16-bit file is what passes. The defaults are a partner game's values.

The answer: `width`, `height`, `hash`, `limit_m` and `report` (`driveable_samples`,
`drive_max_before_m`, `drive_max_after_m`, `max_after_m`, `worst_centroid_m`, `triangles_over`,
`passes_run`). `triangles_over` 0 means every driveable triangle is within the limit. Codes:
`gen_invalid_recipe`, `gen_invalid_input`, `gen_too_large`, `op_bad_param`.

## More procgen nodes

| Node | Pins | Notes |
|---|---|---|
| `terrain.carve_channel` | `in` (splines), `ground` → `out` | One channel per spline, flattened within 0.05 m; flow runs from the first control point to the last. `island_length_m` / `island_width_m` 0 take the defaults. |
| `terrain.carve_fjord` | `in` (splines), `ground` → `out` | `fillet_m` −1 takes `floor_width_m / 4`. |
| `terrain.grooves` | `ground` → `out` | `cross` (bool) adds the second set from the `cross_*` settings. |
| `terrain.open_pit` | `in` (closed splines or polygons), `ground` → `out`, `portals` | One pit per outline. `portals` are points at the foot of each face (`y` the bench height, local +X into the wall). `winding` `seed`, `clockwise` or `counter_clockwise`. Design warnings come out as `pit_warning`. |
| `terrain.slope_mask` | `ground` → `out` (mask) | 1 at or below `min_deg`, 0 at or above `max_deg`, linear between (`invert` flips it). Edits nothing; feed it to scatter or biome rules. |
| `terrain.erode_grid` | `ground` → `out`, `flow`, `deposit`, `wear` (masks) | Pipe-model hydraulic erosion; one terrain edit. See [Terrain erosion maps](terrain-erosion-maps.md). |
| `terrain.erode_thermal_aniso` | `ground` → `out`, `flow`, `deposit`, `wear` (masks) | Talus slumping with a strata dip (`dip_deg`, `talus_dip`, `talus_scarp`); one terrain edit. See [Terrain erosion maps](terrain-erosion-maps.md). |

Channels, fjords and pits read their whole line or outline, so in a tiled bake they extend the halo.

The same four carving operators are `gen.heightfield` recipe operations (`carve_channel`,
`carve_fjord`, `grooves`, `open_pit`; [gen textures](gen-textures.md)), and in Rust they are
`regia_gen::terrain_ops` with the analysis functions (`slope_map`, `curvature_map`,
`max_slope_degrees`, `passable_components`, `find_path`) and `clamp_visual_to_sim`.

### From a partner game's terrain tools (row C-19)

They replace `carve_channel`, `groove_field`, `carve_fjord`, `slope_map`, `curvature_map` and
`find_path` of `tools/terrain/terrain_features.py`, all of `tools/terrain/open_pit.py` except its PNG
helpers, `max_slope_degrees` of `tools/terrain/terrain_erosion.py` and the clamp of
`tools/terrain_visual_fix.py`. Their test cases are ported as `crates/regia_gen/tests/terrain_ops.rs`.
Differences:

- Random choices (island placement, ramp phase, winding, slumps, portals) come from a SplitMix64 stream
  of the seed, not numpy's: the same seed gives a different, equally valid layout.
- Groove wobble uses a two-octave value-noise fBm of its own; the wavelength rule is a partner game's.
- The visual clamp takes both grids by world placement, so a partner game's `i/n` simulation index is one
  `OpGrid` (`cell = world / side`, origin `−world / 2`); its talus and cliff low-pass options, which
  read map-specific textures, are not ported (use `sigma_texels`).
- Grid sizes are limited by `MAX_OP_SAMPLES` (8193 × 8193), not 1024 × 1024.
