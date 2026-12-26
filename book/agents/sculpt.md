# Sculpt meshes through explicit samples

`sculpt.begin`, `sculpt.stroke`, `sculpt.end`, `sculpt.remesh`, `sculpt.set_level`,
`sculpt.undo` and `sculpt.stats` expose the CPU `regia_sculpt` core (ADR-15486).
One session belongs to the attached engine world. All mutations need `edit_scene`;
`sculpt.stats` needs `read`. These methods edit an in-memory mesh, with no asset-file writes.

Start with an indexed mesh or a generated sphere:

```json
{"method":"sculpt.begin","params":{"sphere":{"longitude":500,"latitude":501,"radius":1.0},"brush":{"kind":"draw","radius":0.08,"strength":0.2,"spacing":0.1}}}
```

Initialization returns `{ "job": "sculpt:<n>" }`. Poll `agent.job_status` until
`state` is `done`; its result contains `stats`. A failed job contains an error.
Replacing an existing mesh requires an idle stroke. Supplying neither `mesh` nor
`sphere` continues the existing mesh and immediately returns `{ "active": true }`.
`mesh` is `{ "positions": [[x,y,z], ...], "triangles": [[a,b,c], ...] }`;
the sphere is useful for large fixtures without a large JSON request.

Apply one sample per request, in order:

```json
{"method":"sculpt.stroke","params":{"sample":{"center":[0.0,0.0,1.0],"normal":[0.0,0.0,1.0],"pressure":1.0,"delta":[0.004,0.0,0.0],"world_per_pixel":0.001}}}
```

Every sample contains all five fields. Positions, normals and deltas are in object
space. The normal must be nonzero. Pressure is in `[0,1]`. `world_per_pixel` is the
positive object-space length of one pixel at that sample's depth. No cursor,
camera, timer or random state is read. Save the brush and sample JSON in your own
application if you need replay; this API introduces no persistent asset format.
Identical mesh, brush, samples, build and platform produce identical mesh and mask
hashes. This is not a cross-platform lockstep-simulation contract.

The reply is `{ "stroke": { "stamps", "changed_vertices", "split_edges",
"collapsed_edges", "unresolved_edges" } }` for ordinary unspaced strokes.
Adaptive topology or nonzero spacing returns `{ "job": ... }` instead; poll the
job to obtain that same stroke result before sending the next sample. Set the
optional `background: true` request parameter to offload any other stroke, such
as a large smoothing operation. Inspect `unresolved_edges`: topology
and inversion guards can prevent the requested edge band. Zero strength can run
topology cleanup without deformation. Time the stroke call itself when measuring
brush performance; `sculpt.stats` computes a whole-mesh hash and volume.

Commit an ordinary stroke:

```json
{"method":"sculpt.end","params":{}}
```

`sculpt.end {}` commits one undo entry and returns `stats`; with multiple levels
it returns a job whose result contains `stats`.
`sculpt.end { "cancel": true }` restores the active stroke through a job.
`sculpt.undo {}` restores the latest completed stroke, subdivision or remesh
through a job whose result contains `stats`.
```json
{"method":"sculpt.undo","params":{}}
```

Undo retains changed 128-entry storage nodes for strokes; structural changes keep
the affected level hierarchy. History keeps at most 256 entries and trims old payloads above 128 MiB, retaining
at least the newest entry even if that structural entry is larger.

## Brushes

The brush defaults are `draw`, radius `0.2`, strength `0.5`, `smooth` falloff,
no symmetry, spacing `0`, and no dynamic topology. Brush fields are:

| Field | Values and behavior |
|---|---|
| `kind` | `draw`, `clay_strips`, `inflate`, `smooth`, `flatten`, `pinch`, `crease`, `grab`, `snake_hook`, `mask` |
| `radius` | Object-space radius in `1e-5..=1e5` |
| `strength` | Signed value in `-1..=1`; negative draw/inflate/crease reverse displacement; negative mask erases |
| `falloff` | `smooth` (`1-4d³+3d⁴`), `linear`, `sharp`, `constant` |
| `symmetry` | `{ "x": true, "y": false, "z": true }`; reflections combine; overlapping displacements are averaged and scaled to the largest weight, so seams remain symmetric |
| `spacing` | `0` means one stamp per sample; otherwise `0.001..=2` times radius, with interpolated stamps along segments |
| `detail` | `null`, `{ "world": 0.1 }`, or `{ "screen": 8.0 }`; screen detail multiplies `world_per_pixel` |

Draw uses the sample normal, inflate uses current area-weighted vertex normals,
smooth uses a simultaneous one-ring average, and flatten uses the sample's plane.
Clay strips builds toward a raised plane with a narrow footprint across the
sample delta direction. Pinch contracts in the tangent plane; crease adds narrow
normal displacement. Grab retains its initial selected vertices; snake hook
selects under each new sample. Their movement comes from `delta`.
That delta is movement since the previous explicit sample. Spacing interpolates
it and retains any unapplied remainder until the next stamp; ending a stroke
discards the remainder after its last spaced stamp.
Masks store protected fraction: zero permits deformation, one blocks it.

Dynamic topology splits long edges and collapses safe short edges under the
brush. Its target band is `0.3 * detail .. detail`; guarded edges are reported.
It is incompatible with grab and with a stored multiresolution hierarchy.

## Levels and remeshing

```json
{"method":"sculpt.set_level","params":{"level":1,"create":true}}
```

After ending the stroke, `sculpt.set_level { "level": 1, "create": true }`
subdivides the selected finest level and selects its new child. Subdivision is
interpolatory: old vertices stay fixed, shared edge midpoints create four
triangles per parent. `sculpt.set_level { "level": 0 }` selects an existing
level. Both return jobs. Fine-level edits restrict shared vertices downward;
coarse-level edits interpolate upward while retaining fine displacement.
Switching levels without edits preserves exact bytes. Displacements use object
coordinates, so coarse rotations do not rotate fine detail frames.
If propagation would make another level invalid, the `sculpt.end` job fails and
keeps the stroke active. Cancel it or adjust the edit before ending again.

```json
{"method":"sculpt.remesh","params":{"voxel_size":0.08}}
```

`sculpt.remesh { "voxel_size": 0.08 }` returns a job. It requires a closed,
consistently oriented mesh; samples a signed-distance grid; extracts surface
nets; and applies a measured uniform correction around the surface centroid to
keep volume within 2%. Its job result includes `remesh.input_volume`,
`uncorrected_volume`, `output_volume`, `volume_scale`, `voxel_size` and
`grid_points`, plus `stats`. The correction must remain in `0.9..=1.1`; reduce
voxel size if the surface is ambiguous or loses too much detail. A successful
remesh resets levels and masks, and can be undone.

```json
{"method":"sculpt.stats","params":{"mesh":false}}
```

`sculpt.stats {}` returns `{ "stats": { "vertices", "triangles", "level",
"levels", "stroke_active", "undo_entries", "undo_bytes", "changed_nodes",
"hash", "volume" } }`. `undo_bytes` counts snapshot payloads, excluding container overhead. `mesh: true` also returns `mesh` and `masks`, up to
65,536 vertices. Larger arrays are available through the Rust API.

## Limits and errors

Maximum one million vertices, two million triangles, eight stored levels,
4,096 generated stamps per sample, 50,000 topology operations per reflected stamp,
512 grid points per axis and two million grid points total. Vertex components
must be finite and within `[-1e6,1e6]`. Subdivision and topology can hit limits
before reaching the requested detail. Failed core edits preserve the session.
JSON unknown fields inside mesh, brush and sample objects are rejected.

| Code | Meaning and fix |
|---|---|
| `sculpt_invalid_input` | Invalid mesh indices, coordinates, brush/sample parameters or level. Correct the named field. |
| `sculpt_limit` | Work, mesh, grid or returned-array limit exceeded. Reduce detail/work or query stats without arrays. |
| `sculpt_state` | Missing session, wrong stroke state, incompatible levels, empty undo or worker failure. Initialize, end/cancel, or select the finest level as required. |
| `sculpt_topology` | Degenerate triangle, open input, ambiguous voxel surface or excessive volume correction. Repair the input or reduce voxel size. |
| `sculpt_busy` | A background sculpt job owns the session. Poll `agent.job_status` before another operation. |

`play.expect` and `play.wait_until` can inspect the same stats through the `Sculpt`
resource, for example `{"resource":"Sculpt","path":"triangles","op":"eq","value":500000}`.
As with other agent mutation methods, repeated sample calls obey the configured
mutation and heavy-call rate limits.

Sculpt jobs are not cancellable once started. Read `agent.job_status` while
they run; `sculpt.stats` reports `sculpt_busy` until their session is available.
