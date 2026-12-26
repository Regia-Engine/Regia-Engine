# Collision-aware decomposition

`physics.decompose` cooks a closed triangle mesh into convex hulls using a collision-aware
sampled distance metric and fixed-seed cutting-plane tree search. It reads a cooked mesh asset
or an inline mesh and returns complete hull geometry plus quality and work counters. It is a
read-only, heavy call: assets and live colliders are unchanged. CPU cooking and payload
reads run on a worker; the protocol reply arrives when they finish, while the app keeps
processing frames. One decomposition may run per world.

```json
{"method":"physics.decompose","params":{"asset":"props/bracket.glb#mesh/Bracket/primitive_0","params":{"threshold":0.05,"max_hulls":32,"seed":1234}}}
```

For generated meshes, replace `asset` with `mesh: { "vertices": [[x,y,z], ...],
"triangles": [[i,j,k], ...] }`. Supply exactly one source. An asset is a cooked mesh primitive,
not a model containing multiple primitives. Asset lookup follows `assets.list` paths and ids.

The result contains `hulls: [{ vertices: [[x,y,z]], triangles: [[i,j,k]], volume }]`,
`stats`, and the resolved `params`. Geometry is in the source mesh's local coordinates,
largest volume first. Use the hulls to build a compound collider.

| Parameter | Default | Allowed |
|---|---|---|
| `threshold` | 0.05 | finite, greater than 0, at most 1 |
| `max_hulls` | 32 | 1–64 |
| `resolution` | 2000 | 32–16384 additional samples per surface |
| `seed` | 1234 | unsigned 64-bit integer |
| `mcts_iterations` | 48 | 1–512 expansions/rollouts per accepted cut |
| `mcts_nodes` | 3 | 1–16 positions per normal |
| `mcts_depth` | 3 | 1–6 look-ahead cuts |
| `max_depth` | 12 | 1–16 actual cuts on any path |
| `merge` | true | boolean |

`stats` contains `hull_count`, `max_concavity`, `threshold_met`, `cuts`, `merges`,
`candidate_evaluations`, and `rollouts`. Concavity is the maximum of a sampled symmetric
surface Hausdorff distance and `0.3 * cbrt(3 * abs(hull_volume - part_volume) / (4*pi))`,
after centering and dividing coordinates by the input's largest bounding-box extent.
Vertices and triangle centroids are always sampled, with `resolution` extra area-weighted
samples on each surface. Query distances use actual triangles. Higher resolution improves
sampling coverage but does not certify the continuous maximum.

**Check `stats.threshold_met`.** A hull limit, depth limit, or failed cut can leave a piece
above the requested threshold. The method returns that fact and its hulls for inspection.
The cook API refuses such results with `CollisionCookError::QualityUnmet`.
Fixed mesh order, parameters, seed, build and platform give identical results; this is
an offline cook and does not promise cross-platform lockstep math.

`physics.convex_decompose` remains the existing voxel backend, with a volume-fraction
threshold and cell resolution. Its threshold and resolution are not interchangeable with
this method's length-fraction threshold and sample count.

## Errors

`F0002` messages include a stable bracketed code:

| Code | Meaning |
|---|---|
| `bad_source` | Supply exactly one of `asset` or `mesh`. |
| `bad_params` | Wrong JSON types, unknown fields, or a setting outside its range. |
| `bad_mesh` | Invalid indices, non-finite coordinates, invalid cooked mesh, or failed geometry queries. |
| `mesh_limit` | More than 100000 vertices or 200000 triangles. |
| `empty_mesh` | No nondegenerate triangles. |
| `mesh_not_closed` | Surface is open, nonmanifold, or inconsistently wound. |
| `flat_mesh` | Mesh has no three-dimensional hull. |
| `no_asset_server` | An asset was requested in a host without an AssetServer. |
| `asset_read` | The asset payload could not be read. |

A concurrent request returns `F0002 [decompose_busy]`; wait for the active reply before
retrying. Worker startup/failure uses the internal-error code with `[decompose_worker]`.

Missing cooked asset paths or ids use `F0016`. Standard request, permission and rate-limit
errors also apply. An all-inward closed surface is accepted by reversing its winding;
there is no automatic repair or voxel remeshing for open input.

## Verification

Call `physics.decompose` twice with identical input and seed; compare hull arrays and all
stats. To test constrained quality, set `max_hulls: 1` on a torus and verify
`threshold_met: false`. Use `fuzz.run { target: "collision_decompose_mesh", ... }` to mutate
inline mesh and parameter JSON through validation and the actual decomposition path.

See [Collision cooking](../user-guide/collision-cooking.md) for Rust API and cook choices.
