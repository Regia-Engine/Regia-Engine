# Geometry processing

Use `gen.remesh_uniform`, `gen.remesh_adaptive`, `gen.fair`, `gen.fill_holes`,
`gen.curvature`, `gen.geodesic` or `gen.decimate` on explicit mesh arrays. These pure
read-permission calls take `{ mesh, options? }`. A mesh is
`{ positions: [[x,y,z]], uvs: [[u,v]], triangles: [[a,b,c]], materials: [slot] }`.
UVs may be empty; otherwise one pair per position. Material slots are 0..255,
one per triangle. Indices are zero-based and triangles consistently oriented.
No project, renderer, file access or GPU is needed.

| Operation | Options and defaults |
|---|---|
| `gen.remesh_uniform` | `edge_length: 0.1`, `iterations: 5`, `project: true` |
| `gen.remesh_adaptive` | `min_edge_length: 0.05`, `max_edge_length: 0.2`, `approx_error: 0.01`, `iterations: 5`, `project: true` |
| `gen.fair` | `objective: "area"` or `"curvature"`, `locked_vertices: []`, `max_iterations: 2048`, `tolerance: 1e-9` |
| `gen.fill_holes` | `max_edges: 256`, `material: 0`, `refine: true`, `refinement_iterations: 5` |
| `gen.curvature` | `smoothing_steps: 0` |
| `gen.geodesic` | Required nonempty `sources: [vertex]`, optional `max_distance` |
| `gen.decimate` | `target_triangles: 1000`, optional `max_error` (accumulated squared plane error) |

Editing calls return `{ mesh, stats, hash }`. The output mesh has the same shape as
input; hash is the complete EditMesh hash, including UVs and materials. Stats contain
`vertices`, `triangles`, `edges`, `min_edge_length`, `max_edge_length`,
`mean_edge_length`, `edges_in_band`, `splits`, `collapses`, `flips`, `holes_filled`,
`solver_iterations`, and `target_reached`. Fields for other operations are zero/false.
Remesh band counts use [0.8, 4/3] times the local target; locked edges are included.
Decimation can stop above the face target; always check `target_reached`.

Curvature returns `{ values, stats: { vertices, evaluated } }`; each value is
`{ mean, gaussian, min, max }` or null. Mean and principal values use the unsigned
Laplacian convention; Gaussian curvature retains its sign. Units are inverse mesh
units for mean/principal, inverse square units for Gaussian. Boundary values
interpolate from interior neighbors; isolated vertices and boundaries without
such neighbors are null. Geodesic returns
`{ distances, reached, stats: { vertices, reached } }`; null means unreachable or
beyond the cutoff. Distances approximate intrinsic surface distance, not a chord.
Obtuse stencils use an edge fallback; refinement improves accuracy.

```json
{"method":"gen.geodesic","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"sources":[0]}}}
```

This answers distances `[0,1,1]`. Repeat the call to verify deterministic values.
For a unit sphere, mean/principal curvature approaches 1 and Gaussian approaches 1;
for radius R, these approach 1/R and 1/(R*R). To fair a closed mesh, supply at least
one fixed vertex per component. Area fairing fixes boundaries; curvature fairing
also fixes their one-ring to preserve tangents. A closed mesh without constraints
is refused. Hole filling uses Liepa triangulation, new-edge refinement, uniform
Laplacian relaxation and curvature fairing of the new vertices. Existing edges
and positions remain fixed. Set `refine: false` for triangulation alone. A single isolated triangle cannot be
capped without creating a duplicate face and is refused.

The other calls take the same mesh shape:

```json
{"method":"gen.remesh_uniform","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"edge_length":1}}}
{"method":"gen.remesh_adaptive","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}}
{"method":"gen.fair","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}}
{"method":"gen.curvature","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}}
{"method":"gen.decimate","params":{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"target_triangles":4}}}
```

Fairing this triangle returns it unchanged: every vertex lies on the fixed boundary. The next mesh is a
tetrahedron with one open side; the call closes it (`holes_filled` 1, `triangles` 4):

```json
{"method":"gen.fill_holes","params":{"mesh":{"positions":[[1,1,1],[-1,-1,1],[-1,1,-1],[1,-1,-1]],"uvs":[],"triangles":[[0,1,3],[0,3,2],[1,2,3]],"materials":[0,0,0]},"options":{"max_edges":3}}}
```

## Editor document

The Modeling toolbar's **Mesh tools** menu uses the same kernels. Its counterparts
are `editor.model_remesh_uniform`, `editor.model_remesh_adaptive`,
`editor.model_fair`, `editor.model_fill_holes`, `editor.model_curvature`,
`editor.model_geodesic`, and `editor.model_decimate`. Each takes `{ options? }`
on the open modeling document and returns `{ job: "geometry:<n>" }` immediately.
Poll `agent.job_status { job }`; its final `result` has the same shape as the pure
call. Analysis needs read permission; edits need edit_scene. Each successful edit
is one `editor.undo` step; analysis adds no history. Cancel with
`agent.job_cancel { job }` or `editor.cancel_job { id: job }`. Cancellation discards
the result after the bounded kernel finishes. Closing, replacing or editing the
document during work fails the job with `geometry_stale_document`.

Open a mesh with `editor.model_new`, start one operation, and poll its job before the next:

```text
editor.model_remesh_uniform {"options":{"edge_length":1}}
editor.model_remesh_adaptive {"options":{}}
editor.model_fair {"options":{}}
editor.model_fill_holes {"options":{}}
editor.model_curvature {"options":{}}
editor.model_geodesic {"options":{"sources":[0]}}
editor.model_decimate {"options":{"target_triangles":4}}
```

The fairing menu uses vertices touched by the current selection as additional
fixed anchors (`options.locked_vertices`); the editor agent method accepts this
list explicitly.

Topology tools refuse documents with extra UV channels or explicit marked seam
edges, preserving their side data. They lock UV0 attribute seams, boundaries and
material interfaces. Fairing retains indices and extra channels. The menu shows
completion statistics; the complete analysis arrays are in the job result.

## Limits and errors

At most 32768 input and output vertices. Remesh iterations 1..16; smoothing steps
0..16; hole edge limit 3..256 (larger holes are skipped), refinement passes 1..10; fairing iterations
1..4096 and relative tolerance 1e-12..1e-2; decimation face target at least 4.
Lengths and approximation errors must be positive finite numbers. The optional
geodesic cutoff and quadric error bound must be nonnegative finite numbers.
Unrecognized options are refused. No operation mutates its input on error.

- `geometry_invalid_params`: malformed mesh/options or unknown operation. Fix the
  field named in the message.
- `gen_invalid_input`: invalid topology, degenerate/duplicate face, non-manifold
  vertex/edge, inconsistent orientation, invalid parameter, missing fairing
  constraints, solver nonconvergence or impossible hole triangulation.
- `gen_too_large`: vertex/triangle bound exceeded, including remesh growth. Use a
  coarser target or a smaller mesh.
- `model_no_document`: open a modeling document with `editor.model_new`.
- `geometry_busy`: finish/cancel the current mesh job or viewport drag.
- `geometry_attributes_locked`: topology tools cannot preserve the document's
  extra UV channels or marked seam side data; process a separate copy.
- `geometry_stale_document`: rerun against the current document.
- `job_start_failed`: the worker thread could not start; retry when resources allow.

The kernels use ordered connectivity and stable tie breaks. Projection currently
scans the reference triangles; these tools suit bounded editing meshes. No
wall-clock performance guarantee is implied. No saved content format changes.
