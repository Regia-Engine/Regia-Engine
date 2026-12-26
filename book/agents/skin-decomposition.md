# Fit a deformation cache to bones

Use `asset.decompose` in the desktop editor to turn stable-topology simulation or
vertex animation into a skinning approximation. It needs `assets` permission and
writes no files. It belongs to the `animation` toolset. If toolsets filter
discovery, enable `build` too for job status and cancellation. Runtime-only agents
return `decompose_unavailable`.

```json
{"jsonrpc":"2.0","id":1,"method":"asset.decompose","params":{"clip":{"rest_positions":[[0,0,0],[1,0,0],[0,1,0]],"frames":[[[0,0,0],[1,0,0],[0,1,0]],[[0,0,1],[1,0,1],[0,1,1]]]},"bone_count":1,"iterations":30,"max_influences":1}}
```

The method result is `{ "job": "decompose:<n>" }`. Poll
`agent.job_status { "job": "decompose:<n>" }` until `state` is `done`, `failed` or
`cancelled`. `agent.job_cancel` requests a stop at a fitting boundary. The job
reports completed iterations; one decomposition runs per app at a time.

A successful job's `result` holds:

- `skeleton`: existing runtime skeleton fields, independent root bones named
  `bone_0`, `bone_1`, etc., centroid bind positions and inverse bind matrices.
- `poses`: frame-major local transforms, one per bone. Frame order matches the cache.
- `weights`: vertex-major arrays of `{ "bone": index, "weight": number }`, sorted
  by bone index, positive and summing to one.
- `stats`: `rmse`, `max_error`, `mesh_extent` (rest bounding-box diagonal),
  `normalized_rmse` and `iterations`. Errors measure the returned runtime f32
  skeleton/pose skinning, in the input's units. A zero-extent cache uses absolute
  RMSE as normalized_rmse.

`clip` contains absolute object-space `rest_positions` and `frames`; each frame
must contain the same vertices in the same order. Importers supply this data;
this method does not accept filenames or parse Alembic. `bone_count` is required;
`iterations` defaults to 30 and `max_influences` to 4. Bones: 1..=min(64, vertices/3),
iterations: 1..=1000, influences: 1..=8, at most one million vertex/frame samples
and two billion `vertices * frames * bones^2 * iterations` work units.
Coordinates must be finite with absolute value <=1e15. The protocol's normal
request-byte and nested item limits also apply.

Always inspect `stats.normalized_rmse` before using the approximation. More bones
can improve a fit; fewer influences can increase error. There is no promised
semantic bone identity, automatic anatomical hierarchy, or universal convergence
bound. Same inputs/options on the same executable/target repeat identically.

Errors (RPC `data.code`; worker failures use `error.reason` in job status):

| Code | Meaning / action |
|---|---|
| `decompose_unavailable` | Open the desktop editor or install its pipeline backend. |
| `decompose_invalid_input` | Correct dimensions, coordinates or integer options. |
| `decompose_limit` | Reduce frames, vertices, bone count or iterations. |
| `decompose_numerical` | Factorization or runtime conversion failed; inspect cache conditioning and scale. |
| `decompose_cancelled` | The Rust fitting callback stopped; agent cancellation reports job state cancelled. |
| `decompose_busy` | Poll or cancel the running decomposition before starting another. |
| `decompose_worker` | A worker thread could not start; retry after host resources are available. |

See [the user workflow](../how-to/deformation-to-bones.md) for runtime integration.
