# Runtime impact craters

Carve parameterized impact craters into a live terrain heightfield while a game or demo runs,
updating rendered geometry, virtual-texture pages, painted material layers, scorch darkening,
scatter foliage (inner removal plus a radial outward blowdown ring), grass density, chunked
physics colliders, and tiled navigation, and save the aftermath so a fresh session can reload it
identically (ADR-15936).

Methods: `terrain.carve_crater`, `terrain.crater_state`, `terrain.save_crater_state`,
`terrain.load_crater_state`.

## Frame budgeting

Every large crater is split into horizontal row bands bounded by `samples_per_frame` (default
`8_192`, configurable per call) on `TerrainCraters` and handed to `TerrainHeightPatches` and
`TerrainPaintPatches`. On each frame:

1. `step_terrain_craters` evaluates at most `samples_per_frame` height and painted-weight samples,
   queues the band to `TerrainHeightPatches`, updates `TerrainPaint`, pushes only the dirty band's
   RGBA8 weight planes to `TerrainPaintPatches`, and (on the first band of each crater) applies
   the crater's scorch mark, scatter foliage zone, and grass clearing circle.
2. `apply_terrain_height_patches` writes the band into `Terrain` (`TerrainMap` + `MinMaxPyramid`),
   emits `TerrainHeightsChanged`, and forwards it to a linked `TerrainSharedDraw`.
3. `TerrainSharedDraw::prepare` updates only the touched GPU height/slope/splat mip sub-rectangles
   and invalidates only the touched virtual-texture pages in place (no cache flush).
4. `RuntimeTerrainColliderPlugin` patches its `CollisionHeightfield` and rebuilds at most
   `TerrainColliderConfig::max_chunks_per_frame` touched static heightfield collider chunks per
   frame.
5. `NavWorldPlugin` converts `TerrainHeightsChanged` world bounds into `NavRegionQueue` boxes so
   `NavTileCache` rebuilds only affected nav tiles incrementally.
6. `ScatterRuntimePlugin` re-sits tiles intersecting the crater and its blowdown ring under
   `ScatterField::resit_budget`, removing instances inside `foliage_clear_radius_m` and flattening
   instances across `(foliage_clear_radius_m, foliage_blowdown_radius_m]` radially outward along
   the local ground tangent.

Pass `"immediate": true` to carve synchronously in one call (useful for offline authoring or
deterministic test setup).

## terrain.carve_crater

Carves a bowl, raised rim, and power-law ejecta blanket into the first `Terrain` (lowest entity
id). Every physical size is parameterized: pass `diameter_m` or `radius_m` (not both) to initialize
simple-crater proportions (depth `0.20 * D`, rim height `0.04 * D`, ejecta reach `2.5 * R`), then
override any field.

```json
{
  "center": [0.0, 0.0],
  "diameter_m": 90.0,
  "crater_material_layer": 1,
  "ejecta_material_layer": 2,
  "samples_per_frame": 8192,
  "immediate": false,
  "buried_body": {
    "size_m": [13.0, 4.7, 5.5],
    "burial_fraction": 0.5
  }
}
```

Parameters:

- `center` (required, array of 2 numbers): world-space `[x, z]` impact center in meters.
- `diameter_m` / `radius_m` (number, pass exactly one): rim-to-rim diameter or rim-crest radius
  (`> 0`, meters).
- `depth_m` (number, optional): bowl depth below pre-impact surface (`>= 0`, default `0.20 * D`).
- `rim_height_m` (number, optional): raised rim crest height (`>= 0`, default `0.04 * D`).
- `ejecta_extent` (number, optional): outer ejecta reach in multiples of `radius_m` (`> 1`,
  default `2.5`).
- `ejecta_falloff` (number, optional): power-law decay exponent (`> 0`, default `3.0`).
- `central_peak_m` (number, optional): optional central uplift height (`>= 0`, default `0.0`).
- `central_peak_radius_frac` (number, optional): central peak width fraction of `radius_m` (`> 0`,
  default `0.12`).
- `rim_noise_amplitude` (number, optional): deterministic azimuthal irregularity (`0..=0.5`,
  default `0.10`).
- `seed` (integer, optional): deterministic seed for rim irregularity and blowdown jitter
  (default `1`).
- `scorch_radius_m` (number, optional): scorch darkening radius (`>= 0`, `0` disables scorch,
  default `1.40 * R`).
- `scorch_strength` (number, optional): peak scorch darkening (`0..=1`, default `0.90`).
- `crater_material_layer` (integer, optional): terrain layer index (`0..7`) painted across the
  crater bowl and inner rim.
- `crater_material_radius_m` (number, optional): interior material radius (`>= 0`, default
  `1.10 * R`).
- `crater_material_strength` (number, optional): interior material blend (`0..=1`, default `1.0`).
- `ejecta_material_layer` (integer, optional): terrain layer index (`0..7`) painted across the
  raised rim and ejecta blanket.
- `ejecta_material_radius_m` (number, optional): outer ejecta material radius (`>= 0`, default
  `2.20 * R`).
- `ejecta_material_strength` (number, optional): ejecta material peak blend (`0..=1`, default
  `0.75`).
- `foliage_clear_radius_m` (number, optional): scatter removal radius (`>= 0`, default
  `1.05 * R`).
- `foliage_blowdown_radius_m` (number, optional): outer radial blowdown radius
  (`>= foliage_clear_radius_m`, default `2.50 * R`).
- `foliage_blowdown_full_frac` (number, optional): fraction of blowdown ring held at peak tilt
  before smoothstep taper (`0..=1`, default `0.45`).
- `foliage_blowdown_tilt_rad` (number, optional): peak outward tilt from vertical in radians
  (`0..=PI/2`, default `1.42`).
- `foliage_blowdown_sink` (number, optional): extra base sink fraction of instance height when
  flattened (`0..=0.5`, default `0.15`).
- `grass_clear_radius_m` (number, optional): grass clearing inner radius (`>= 0`, default
  `1.35 * R`).
- `grass_feather_m` (number, optional): outer grass feather width (`>= 0`, default `0.35 * R`).
- `samples_per_frame` (integer, optional): per-frame evaluation budget (`1..=4194304`).
- `immediate` (boolean, optional): apply all height/paint bands, side effects, and collider chunks
  synchronously (default `false`).
- `dry_run` (boolean, optional): validate and preview affected footprint, frame estimate, and
  optional `buried_body_pose` without mutating the terrain (default `false`).
- `buried_body` (object, optional): `{ size_m: [length, width, height], burial_fraction?, pitch_rad?, roll_rad?, yaw_rad? }`
  computes the resting world pose of an impactor box embedded in the crater floor.

Reply: `{ applied, dry_run, immediate, id?, center, radius_m, diameter_m, height_reach_m, depth_m, rim_height_m, pre_impact_y, floor_y, rim_y, rect, estimated_samples, samples_per_frame, estimated_frames, pending_craters?, pending_samples?, buried_body_pose }`.

## terrain.crater_state

Read-only inspection of runtime crater progress, recorded craters, side-effect counts, aftermath
digest, and chunked terrain collider synchronization.

```json
{}
```

Reply: `{ has_terrain, has_craters_resource, idle, pending_craters, pending_samples, samples_per_frame, last_frame_samples, craters, scorch_count, foliage_zone_count, grass_clear_count, digest, collider }`.

Poll until `idle` is `true` and `collider.synced` is `true` (when `RuntimeTerrainColliderPlugin`
is installed) before calling `terrain.save_crater_state`.

## terrain.save_crater_state

Atomically serializes the aftermath state (`RGCR` v1 binary container) to a project-relative path
under the project root. Captures quantized height patches, painted layer weight patches, scorch
marks, scatter foliage removal/blowdown zones, grass clearing circles, and crater records.

```json
{ "path": "aftermath/impact.crater.bin" }
```

Reply: `{ path, bytes, version, craters, height_patches, paint_patches, scorches, foliage_zones, grass_clears, digest }`.

## terrain.load_crater_state

Loads a saved `RGCR` v1 aftermath file under the project root onto the first `Terrain`, verifying
grid dimensions, world extent, height scale/offset, and grid origin, and restoring heights,
material paint, scorches, foliage blowdown zones, grass density, collision chunks, and navigation
so a demo can launch directly in the aftermath.

```json
{ "path": "aftermath/impact.crater.bin", "immediate": true }
```

Parameters:

- `path` (required, string): project-relative path to a saved `RGCR` v1 file.
- `immediate` (boolean, optional): apply height patches, scatter re-sit, and collider rebuild
  immediately (default `true`; pass `false` to stream height bands through `TerrainHeightPatches`).

Reply: `{ path, bytes, immediate, version, craters, height_patches, paint_patches, scorches, foliage_zones, grass_clears, digest }`.

## Error codes

| Code | When |
| --- | --- |
| `crater_bad_center` | `center` is not two finite world-space meters `[x, z]` |
| `crater_bad_radius` | `diameter_m` or `radius_m` is not finite and strictly positive |
| `crater_bad_depth` | `depth_m`, `rim_height_m`, `central_peak_m`, or `central_peak_radius_frac` is out of range |
| `crater_bad_ejecta` | `ejecta_extent <= 1`, `ejecta_falloff <= 0`, or `rim_noise_amplitude` outside `0..=0.5` |
| `crater_bad_scorch` | `scorch_radius_m < 0` or `scorch_strength` outside `0..=1` |
| `crater_bad_material` | material layer index exceeds `terrain.layers`, or radius/strength out of range |
| `crater_bad_foliage` | foliage clear/blowdown radii, `full_frac`, `tilt_rad`, or `sink` out of range |
| `crater_bad_grass` | `grass_clear_radius_m` or `grass_feather_m` is negative or non-finite |
| `crater_too_many` | recorded craters reached the limit (`64`) |
| `crater_carve_in_progress` | `terrain.save_crater_state` called while a budgeted carve is still pending |
| `crater_state_read` | `terrain.load_crater_state` could not read the file under the project root |
| `crater_state_write` | `terrain.save_crater_state` could not write atomically under the project root |
| `crater_state_decode` | saved blob fails `RGCR` magic/bounds/size validation |
| `crater_state_version` | saved blob has an unsupported `RGCR` format version |
| `crater_state_mismatch` | saved terrain grid, world extent, height range, or grid origin does not match the target terrain |
| `F0003` | no `Terrain` entity exists in the world |

<!-- example-calls -->
## Example calls

Preview a 90 m crater and resting pose for a half-buried 13 m × 4.7 m × 5.5 m body:

```text
terrain.carve_crater { "center": [0.0, 0.0], "diameter_m": 90.0, "dry_run": true, "buried_body": { "size_m": [13.0, 4.7, 5.5], "burial_fraction": 0.5 } }
```

Carve incrementally with scorch, material change, foliage blowdown, and grass clearing:

```text
terrain.carve_crater { "center": [0.0, 0.0], "diameter_m": 90.0, "crater_material_layer": 1, "ejecta_material_layer": 2, "samples_per_frame": 8192 }
```

Poll until idle and collider-synced:

```text
terrain.crater_state {}
```

Save the aftermath for a demo starting directly after impact:

```text
terrain.save_crater_state { "path": "aftermath/impact.crater.bin" }
```

Reload identically in a fresh session:

```text
terrain.load_crater_state { "path": "aftermath/impact.crater.bin", "immediate": true }
```
