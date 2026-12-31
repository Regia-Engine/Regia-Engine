# Volumetric flight navigation

3D sparse-voxel-octree (SVO) navigation for flying agents (`regia_nav_det::flight`, `regia_nav::flight`,
`regia_nav::det_view::DetFlightView`, ADR-17305, `docs/specs/147-voxel-flight-nav.md`).

The octree is built at load from the same collision triangle soup that feeds `NavMeshBuilder` / `NavTileCache`
(no cooked binary disk format). Each cubic tile holds a sparse octree down to 4×4×4 (`u64`) bitmask leaves with
conservative per-agent radius inflation, 6-direction neighbor links across octree levels and tile borders,
incremental per-tile/region rebuilds, bounded memory reporting, Lazy Theta* any-angle 3D pathfinding with
time-sliced resumable jobs, 3D ORCA local avoidance (`FlightCrowd`), and take-off/landing hand-off with
`NavMesh` and `NavCrowd`.

## Methods

```text
nav.flight_build { "boxes": [{ "min": [0, 0, 0], "max": [32, 1, 32] }], "voxel_size": 1.0, "tile_voxels": 32, "agent_radius": 0.5 }
nav.flight_path { "from": [4, 8, 4], "to": [28, 8, 28], "min_altitude": 2, "max_altitude": 24 }
nav.flight_status {}
```

### `nav.flight_build`

Builds a `FlightTileCache` from `triangles` (`[[[x,y,z],[x,y,z],[x,y,z]], ...]`) and/or axis-aligned `boxes`
(`[{ "min": [x,y,z], "max": [x,y,z] }, ...]`), or incrementally rebuilds only tiles touched by `region`
(`{ "min": [x,y,z], "max": [x,y,z], "create_missing"?: bool }`) when `region` is present.

Closed collision meshes block their interiors. Open or non-manifold meshes block the inflated
surface only. For a region update, pass the complete geometry of each solid crossing the updated
tiles. A tile can sit entirely inside a building even when none of its walls intersect that tile.
Use `publish_det: true` on each update that should replace the published map. Check the digest in
`nav.flight_status` to distinguish independent builds that have the same revision.

Optional fields:
- `voxel_size`: fine leaf voxel size in meters (`0.1..=10.0`, default `1.0`).
- `tile_voxels`: tile edge length in fine voxels (`8`, `16`, `32`, or `64`; default `32`).
- `agent_radius`: conservative inflation radius in meters (`0..=50`, default `0.5`).
- `max_memory_bytes`: hard memory cap in bytes (`>= 4096`, default `67108864`). A build stops at the first
  tile over the cap, so a request for far too large an area fails early with `nav_flight_memory_budget`.
- `bounds_min`, `bounds_max`: explicit world bounds in meters (allows empty open-sky builds when omitted geometry).
- `sky_padding`: extra open-sky headroom above geometry when `bounds_max` is omitted (default `32.0`).
- `threads`: worker threads for deterministic parallel tile construction (`1..=16`, default `1`; identical digest across all thread counts).
- `publish_det`: when `true`, also publishes the octree to `DetFlightView`.

Returns `{ mode, tiles, rebuilt_tiles, nodes, leaf_bricks, occupied_voxels, memory_bytes, max_memory_bytes, revision, digest, bounds }`.

### `nav.flight_path`

Plans an any-angle 3D Lazy Theta* path from `from` to `to` over `FlightTileCache` (or over `DetFlightView` when
`det: true`). With the default costs the search favors open air over narrow gaps. A route can
be longer than the shortest route. Compare path digests only between peers using the same flight
answer version (currently 2, ADR-17345).

Optional fields:
- `min_altitude`, `max_altitude`: altitude floor and ceiling in meters.
- `no_fly`: array of forbidden 3D volumes:
  - `{ "shape": "box", "min": [x,y,z], "max": [x,y,z] }`
  - `{ "shape": "cylinder", "base": [x,y,z], "radius": r, "height": h }`
  - `{ "shape": "sphere", "center": [x,y,z], "radius": r }`
- `snap_radius`: maximum distance in meters to snap a blocked start or goal to the nearest free valid voxel (default `8.0`).
- `max_expansions`: node expansion budget (`1..=1000000`, default `32768`).
- `smooth`: enable cost-preserving 3D string pulling and clearance-preserving corner smoothing (default `true`).
- `smooth_iterations`: corner-smoothing passes (`0..=8`, default `2`).
- `budget_per_step`: execute via the resumable `FlightPathJob::step` time-sliced API with this per-slice budget (`1..=100000`).
- `det`: query the published `DetFlightView` resource (`true`) instead of `FlightTileCache` (`false`, default).

The call returns the completed search. `slices` counts the steps used to reach it, including when
`det` is true and only the published map is available. Omit `budget_per_step` for a one-shot query.

Returns `{ path: { waypoints, length, cost, expansions, snapped_start, snapped_goal, digest, slices } | null, reason, revision, octree_digest, det }`.
When no route exists, `path` is `null` and `reason` is one of `nav_flight_start_blocked`, `nav_flight_goal_blocked`,
`nav_flight_no_path`, or `nav_flight_budget_exceeded`.

### `nav.flight_status`

Read-only status summary of `FlightTileCache`, `FlightCrowd`, `FlightQueryQueue`, and `DetFlightView`.
Returns `{ built, tiles, nodes, leaf_bricks, occupied_voxels, memory_bytes, max_memory_bytes, voxel_size, tile_voxels, agent_radius, revision, digest, bounds, loaded_cells, crowd, queue, det_view }`.

## Error codes

| Code | Method(s) | Meaning |
|---|---|---|
| `F0003` | `nav.flight_build`, `nav.flight_path` | Missing flight octree or `DetFlightView` resource. |
| `nav_flight_invalid_params` | `nav.flight_build` | Non-finite vertices or out-of-range voxel/tile/radius/memory parameters. |
| `nav_flight_invalid_region` | `nav.flight_build` | Incremental rebuild region is non-finite or exceeds `MAX_FLIGHT_TILES`. |
| `nav_flight_memory_budget` | `nav.flight_build` | Build or incremental update exceeds `max_memory_bytes`. |
| `nav_flight_no_geometry` | `nav.flight_build` | No triangles, no boxes, and no explicit `bounds_min`/`bounds_max` supplied. |
| `nav_flight_no_octree` | `nav.flight_build`, `nav.flight_path` | No `FlightTileCache` resource is installed yet. |
| `nav_flight_too_many_tiles` | `nav.flight_build` | Requested world bounds exceed `MAX_FLIGHT_TILES`. |
| `nav_flight_invalid_query` | `nav.flight_path` | Invalid endpoints, inverted altitude band, malformed `no_fly` volume, or invalid budget. |
| `nav_flight_no_det_octree` | `nav.flight_path` | `det: true` requested before any octree was published to `DetFlightView`. |
