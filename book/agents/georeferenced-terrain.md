# Georeferenced terrain generation

Use a square meter-spaced north-up 16-bit PNG or RAW DEM. Supply its absolute
ellipsoidal elevation range and the WGS84 geographic coordinate of the grid center.
This workflow does not infer a CRS, reproject angular rasters, fetch online tiles
or convert geoid heights. X is east, Y is up, and negative Z is north.

`editor.terrain_georeference` (read) previews the anchor without changing anything:

```json
{"georeference":{"latitude_deg":45.0,"longitude_deg":-73.0,"altitude_m":20.0}}
```

The result is `{ecef_m, east, up, south, crs:"EPSG:4979"}`, in double precision.
`crs` identifies the geographic anchor; `ecef_m` is Earth-centered Cartesian
meters (EPSG:4978).
`terrain_georeference_bad_params` means coordinates or fields are invalid.
Latitude is [-90,90], longitude [-180,180], altitude [-12000,100000] meters;
all values must be finite.

To generate, call existing `editor.terrain_create` with `name`, `heightmap`,
`cell_size`, `height_range` and the same `georeference` object. For example:

```json
{"name":"survey","heightmap":"assets/dem.png","cell_size":1.0,"height_range":[10.0,110.0],"georeference":{"latitude_deg":45.0,"longitude_deg":-73.0,"altitude_m":20.0},"async":true}
```

Follow the ordinary [terrain creation](terrain-editing.md) job and undo workflow.
The New terrain dialog has matching WGS84 controls. The generated terrain keeps
all counts and their north-up row order (row zero is minimum Z, the north edge),
and subtracts the anchor altitude from its world elevation range. The source layer sidecar
retains `(georeference:(latitude_deg:45.0,longitude_deg:-73.0,altitude_m:20.0))`
inside `.meta` v3 settings. Its anchor participates in the terrain cook hash.
Reimport reads the already-local generated PNG; it preserves the existing local row order.

Vertex-centered samples and an extent at most 20 km are required; other
registration, excessive extent, a flat source or invalid coordinates refuse with
`terrain_georeference_bad_params`. Existing create size/path/IO errors still apply.
Ordinary local terrain creation is unchanged when `georeference` is omitted.
`.meta` stays v3: the anchor is an additive terrain importer key, the released
v2→v3 step leaves settings text unchanged, and there is no v4 step.

Tests: `cargo test -p regia_asset --lib georeference`,
`cargo test -p regia_editor --lib georeference`, and
`cargo test -p regia_editor --test parity_nice_b georeference` cover the reference
frame, migration, north-up row order, local altitude, publication and cache-key change.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.terrain_georeference {"georeference": {}}
```
