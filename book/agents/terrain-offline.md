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
- `resample`: give `target` GridFrame. Bilinear interpolation at each target world position,
  inclusive far edges, with no extrapolation. The result is `{frame, heights}`. No antialias
  filter is applied: downsampling may lose fine detail.
- `pads`: `settings: {size:[cols,rows],stride:1,limit:8}`. Footprints at least 2x2 samples,
  positive stride, limit 1..256. Ranks mean-height pads by RMS height deviation, ties by row
  then column; returns local half-open `rect`, world `center`, `height_m`, `rms_deviation_m`.
  Candidates may overlap. This ranks flatness; it does not certify slope, access or foundations.
- `tube`: `settings: {path:[[0,0,0],[0,0,10]],radius_m:2,sides:16,roughness:0.1,seed:7}`.
  Returns indexed positions and smooth inward normals, with open ends and no duplicated seam.
  Rings transport their radial axis by projection; seeded radial noise gives rough walls.
  2..4096 path points, 3..128 sides, at most 65536 vertices, positive radius, roughness 0..0.5.
  Repeated points, reversing tangents and collapsed/overflowed geometry are refused. The caller
  must check self-intersections and own collision; this is a presentation mesh.

Protocol input/output grids are capped at 65536 samples. Rust resampling/diff use the existing
8193² operator cap; pad analysis accepts up to 4 million samples for its two summed-area tables.
All heights and coordinates must be finite. Invalid grids return `op_bad_grid`, invalid settings,
coverage, paths or tube geometry return `op_bad_param`, and non-finite heights return
`op_non_finite`. Missing/mistyped JSON fields return `F0002`. No operation writes a file.

For the loaded editor/play terrain, use `terrain.analyze` with `kind:"pads"` and
`params:{size:[16,16],stride:4,limit:8}`; optional `rect` limits the search. Returned pad rectangles
are local to that search window, and centers are world coordinates. Use `terrain.apply_operator`
with `op:"flatten_pad"` to apply a selected pad, including its preview/dry-run path.

Existing tools already cover `terrain.apply_operator` ops `carve_channel`, `carve_fjord`,
`grooves`, `open_pit` and `terrain.analyze` kinds `slope`, `max_slope`, `components`, `path` and
`curvature`; see [Terrain operators](terrain-ops.md). Their implementation remains in
`regia_gen::terrain_ops`; the new grid/tube APIs live in `regia_terrain::ops::{tools,tube}`.

Tests: `cargo test -p regia_terrain --test offline_tools`,
`cargo test -p regia_agent --lib terrain_offline`, and existing `regia_gen --test terrain_ops`.

`operation:"slope"` or `"walkability"` also returns full row-major `degrees` and `walkable`
maps. It uses the steepest eight-neighbor absolute rise/run in world units; unlike the existing
central-difference analysis, opposing links do not cancel at ridges. `max_slope_deg` defaults to
30 and must be in [0,90). This conservative local mask does not certify clearance/connectivity.
