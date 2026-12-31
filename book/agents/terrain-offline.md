# Offline terrain tools

`terrain.offline_tools` runs without a terrain resource, renderer or editor. It is read-only and
heavy. Coordinates and sample ordering follow `regia_terrain::ops::GridFrame`: row-major,
world `(x,z) = origin + (first + [col,row]) * cell_m`. `first` defaults to `[0,0]`.
No heightfield format changes or implicit quantization occur.

```json
{"method":"terrain.offline_tools","params":{"operation":"diff","frame":{"cols":2,"rows":2,"cell_m":[1,1],"origin":[0,0]},"heights":[0,0,0,0],"after":[0,1,-2,0],"tolerance_m":0.01}}
```

- `diff`: same-grid `after - heights`; reports `changed_samples` strictly above tolerance,
  `max_abs_m`, first `max_at` local column/row, `mean_delta_m` and `rms_delta_m`. Sub-tolerance
  differences still contribute to every statistic except the count. Inputs must share the frame.
- `resample`: give `target` GridFrame and optional `settings: {filter: "triangle"|"lanczos3"|"bilinear"}`.
  Defaults to `triangle`, a separable scaled Bartlett/tent low-pass filter (`support = max(ratio, 1.0)`
  per axis): identical to bilinear interpolation when upsampling or at 1:1 scale, and antialiased
  without ringing or overshoot when downsampling. `lanczos3` selects a deterministic three-lobe
  windowed-sinc filter (`det_sin`); `bilinear` selects raw point interpolation. Both far edges are
  inclusive and extrapolation is refused. The result is `{frame, heights}`.
- `pads`: `settings: {size:[cols,rows],stride:1,limit:8,safety?:{...}}`. Footprints at least 2x2
  samples, positive stride, limit 1..256. Evaluates foundation safety on every candidate (interior
  steepest 8-neighbor slope, maximum cut/fill depth, surrounding apron slope and step, and
  full-apron coverage) and ranks safe foundations ahead of unsafe ones, then by composite
  `safety_score` (`[0, 1]`), then RMS height deviation, then row and column. Returns local
  half-open `rect`, world `center`, `height_m`, `rms_deviation_m`, and `foundation` metrics
  (`max_cut_fill_m`, `interior_max_slope_deg`, `apron_max_slope_deg`, `apron_max_step_m`,
  `has_full_apron`, `safe`, `safety_score`). Optional `safety` overrides
  `max_interior_slope_deg` (15), `max_apron_slope_deg` (25), `max_cut_fill_m` (1.5),
  `max_apron_step_m` (3.0), `apron_samples` (1, max 32), `require_full_apron` (false), and
  `reject_unsafe` (false). Candidates may overlap.
- `tube`: `settings: {path:[[0,0,0],[0,0,10]],radius_m:2,sides:16,roughness:0.1,seed:7}`.
  Returns indexed `positions`, smooth inward `normals`, `indices`, static triangle-mesh
  `collision` (`{vertices, indices}` matching `CollisionTriMesh`), and world `bounds_min` /
  `bounds_max`, with open ends and no duplicated seam. Rings transport their radial axis by
  projection; seeded radial noise gives rough walls. 2..4096 path points, 3..128 sides, at most
  65536 vertices, positive radius, roughness 0..0.5. Repeated points, reversing tangents,
  tight-bend ring foldovers, non-adjacent triangle self-intersections, and collapsed/overflowed
  geometry are deterministically refused with `op_bad_param`.

Protocol input/output grids are capped at 65536 samples. Rust resampling/diff use the existing
8193² operator cap; pad analysis accepts up to 4 million samples for its summed-area and
sliding-window extrema tables. All heights and coordinates must be finite. Invalid grids return
`op_bad_grid`, invalid settings, coverage, paths or tube geometry return `op_bad_param`, and
non-finite heights return `op_non_finite`. Missing/mistyped JSON fields return `F0002`. No
operation writes a file.

For the loaded editor/play terrain, use `terrain.analyze` with `kind:"pads"` and
`params:{size:[16,16],stride:4,limit:8,safety?:{...}}`; optional `rect` limits the search.
Returned pad rectangles are local to that search window, centers are world coordinates, and each
candidate carries `foundation` safety metrics. Use `terrain.apply_operator` with
`op:"flatten_pad"` to apply a selected pad, including its preview/dry-run path.

Existing tools already cover `terrain.apply_operator` ops `carve_channel`, `carve_fjord`,
`grooves`, `open_pit` and `terrain.analyze` kinds `slope`, `max_slope`, `components`, `path` and
`curvature`; see [Terrain operators](terrain-ops.md). Their implementation remains in
`regia_gen::terrain_ops`; the grid/tube APIs live in `regia_terrain::ops::{tools,tube}`.

Tests: `cargo test -p regia_terrain --test offline_tools`,
`cargo test -p regia_agent_world --lib terrain_offline`, and existing `regia_gen --test terrain_ops`.

`operation:"slope"` or `"walkability"` also returns full row-major `degrees` and `walkable`
maps. It uses the steepest eight-neighbor absolute rise/run in world units; unlike the existing
central-difference analysis, opposing links do not cancel at ridges. `max_slope_deg` defaults to
30 and must be in [0,90). This conservative local mask does not certify clearance/connectivity.
