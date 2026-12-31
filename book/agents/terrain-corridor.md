# Terrain cut-and-fill corridors

`terrain.corridor_preview`, `terrain.corridor_apply` and `terrain.corridor_volumes` carve roads,
rail beds, canals, levees and ramps into a `Terrain` along a spline centerline with real cut banks,
fill embankments, catch points, non-destructive edit layers, mask rasters and earthwork volume
reports (`docs/specs/82-terrain-editing.md` § 16, ADR-16089).

`terrain.corridor_preview` and `terrain.corridor_volumes` are read-only and never mutate the
terrain. `terrain.corridor_apply` requires `edit_scene` permission, writes only modified cells into
a new `Add` terrain edit layer (non-destructive and undoable in one step), records cut/fill/bank
mask rasters on `TerrainCorridorMasks`, and optionally writes 8-bit grayscale PNG masks under the
project root.

## Agent methods

```json
{"method":"terrain.corridor_preview","params":{"points":[[-12.0,6.0,0.0],[12.0,6.0,0.0]],"profile":{"bed_half_width_left_m":4.0,"bed_half_width_right_m":4.0,"cut_slope_hv":1.5,"fill_slope_hv":2.0,"vertical":{"mode":"SplineY","vertical_curve_k_m":0.0}}}}
```

```json
{"method":"terrain.corridor_volumes","params":{"points":[[-12.0,6.0,0.0],[12.0,6.0,0.0]],"profile":{"bed_half_width_left_m":4.0,"bed_half_width_right_m":4.0,"cut_slope_hv":1.5,"fill_slope_hv":2.0,"vertical":{"mode":"SplineY","vertical_curve_k_m":0.0}}}}
```

```json
{"method":"terrain.corridor_apply","params":{"points":[[-12.0,6.0,0.0],[12.0,6.0,0.0]],"layer_name":"main_road","mask_dir":"out/masks"}}
```

```json
{"method":"terrain.corridor_preview","params":{"road_asset":"roads/highway.road.ron","include_connected_roads":true}}
```

## Parameters

All three methods accept:

- `entity` (integer, optional): target `Terrain` entity id. Omitted picks the lowest-id `Terrain`.
- `spline_entity` (integer, optional): entity holding a `regia_scene::spline::Spline` component
  (and optional `GlobalTransform` / `Transform`). Pass spline input (`spline_entity`/`points`) OR a
  road reference (`road_asset`/`road_entity`/`road_entities` or `profile.source_road`).
- `points` (array, optional): inline control points `[[x, y, z], ...]`.
- `closed` (boolean, optional): whether inline `points` form a closed loop (default `false`).
- `profile_path` (string, optional): project-relative `.corridor.ron` file (`docs/formats/corridor-ron.md`).
  Pass either `profile_path` or `profile`; omitting both uses `CorridorProfile::default()`. If the
  profile contains `source_road` and neither `spline_entity` nor `points` is passed, the linked
  road asset and scene `RoadOf` splines resolve automatically.
- `profile` (object, optional): inline `CorridorProfile` JSON object overriding defaults.
- `road_asset` (string, optional): project-relative `.road.ron` v1 asset path driving bed width,
  shoulders, crown cross-fall and matching `RoadOf` splines (frozen `.road.ron` v1 is unchanged).
- `road_entity` (integer, optional): single road spline entity id (uses its `RoadOf` `.road.ron`
  asset or `road_asset`).
- `road_entities` (array of integers, optional): multiple road spline entity ids evaluated together
  with smooth multi-road junction blending (`docs/specs/82-terrain-editing.md` § 16.7, ADR-16096).
- `road_name` (string, optional): scene entity `Name` filter when resolving road splines by
  `road_asset`.
- `station_range_m` (array `[start_m, end_m]`, optional): horizontal station slice along the matched
  road spline.
- `include_connected_roads` (boolean, optional): when `true`, expands a road selection to include
  any intersecting `RoadOf` splines in the scene so junctions blend without vertical steps (default
  `false`).

`terrain.corridor_apply` also accepts:

- `layer_name` (string, optional): name of the new `Add` edit layer (default `"corridor"`).
- `bank_material_layer` (integer, optional): terrain material channel (`0..8`) painted where
  `bank_mask > 0` inside the edit layer.
- `mask_dir` (string, optional): project-relative directory where `<layer_name>_cut.png`,
  `<layer_name>_fill.png` and `<layer_name>_bank.png` (8-bit grayscale) are written atomically.
  Absolute paths, `..` and symlink escapes outside the project root are refused.

## Return shapes

- `terrain.corridor_preview` returns `entity`, `branch_count`, `road_revision_hash` (`null` for
  non-road corridors), `length_m`, `station_count`, `modified_cells`, `dirty_rect`,
  `footprint_bounds_xz`, `left_catch_line`, `right_catch_line`, `stations`, `clamped_stations`,
  `junctions` (`[{center_xz, elevation_y, core_radius_m, branch_indices, max_bed_step_m,
  max_excess_step_m}]`), `mask_counts` (`{cut, fill, bank}`), `volumes` summary and
  `determinism_hash` (64-char BLAKE3 hex).
- `terrain.corridor_apply` returns `entity`, `branch_count`, `road_revision_hash`, `layer_id`,
  `layer_name`, `recomputed_samples`, `modified_cells`, `dirty_rect`, `clamped_stations`,
  `junctions`, `mask_counts`, `mask_files`, `volumes` summary and `determinism_hash`.
- `terrain.corridor_volumes` returns `entity`, `branch_count`, `road_revision_hash`, `length_m`,
  `cell_cut_m3`, `cell_fill_m3`, `cell_net_m3`, `aea_cut_m3`, `aea_fill_m3`, `aea_net_m3`,
  `discretization_bound_m3`, `within_bound`, `clamped_stations`, `junctions`, `stations`
  (`station_m`, `cut_area_m2`, `fill_area_m2`, `cumulative_cut_m3`, `cumulative_fill_m3`,
  `mass_haul_ordinate_m3`) and `determinism_hash`.

## Errors

- `corridor_spline_not_found`: `spline_entity` does not exist or has no `Spline` component.
- `corridor_profile_read`: `profile_path` could not be read from disk.
- `corridor_file_too_large`: a `.corridor.ron` file exceeds 1 MiB.
- `corridor_unsupported_version`: `format_version` is not `1`.
- `corridor_parse_error`: malformed RON or unknown field in `.corridor.ron`.
- `corridor_invalid_profile`: a profile field is non-finite or outside its documented bounds.
- `corridor_invalid_spline`: fewer than 2 points, non-finite coordinates, or zero horizontal length.
- `corridor_too_many_stations`: alignment exceeds 65,536 sampled stations.
- `corridor_mask_io`: failed to encode or write a PNG mask raster.
- `corridor_road_no_project`: no project root is open to load a `.road.ron` asset.
- `corridor_road_invalid_path`: `road_asset` is empty, absolute, contains `..`, or escapes the project root.
- `corridor_road_not_found`: referenced `.road.ron` file does not exist or cannot be read.
- `corridor_road_parse_error`: `.road.ron` exceeds 1 MiB or fails `RoadProfile::from_ron` validation.
- `corridor_road_entity_not_found`: an explicit `road_entity` / `road_entities` id does not exist or has no `Spline`.
- `corridor_road_spline_not_found`: no scene `Spline` + `RoadOf` matched the requested `road_asset` / `road_name`.
- `edit_layer_no_terrain`: `terrain.corridor_apply` was called on an entity that has no terrain.
- `edit_layer_*` / `F0002` / `F0003`: standard edit-layer, parameter and path-confinement codes.

## Tests

`cargo test -p regia_terrain --lib corridor`

`cargo test -p regia_procgen --lib road_corridor`

`cargo test -p regia_agent_world --lib terrain_corridor`
