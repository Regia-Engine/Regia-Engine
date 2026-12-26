# Catmull-Clark with creases

The polygon-modeling document has a session subdivision modifier. Open a cage with
`editor.model_new`, configure it with `editor.model_subdivision`, assign sharpness with
`editor.model_crease`, then inspect `editor.model_subdivision_preview`.

```json
{"method":"editor.model_new","params":{"seed":"box","size":[2,2,2]}}
{"method":"editor.model_subdivision","params":{"enabled":true,"level":2,"boundary":"edges","uv_interpolation":"smooth_boundary"}}
{"method":"editor.model_crease","params":{"edges":[[0,1]],"sharpness":2}}
{"method":"editor.model_crease","params":{"vertices":[0],"sharpness":"inf"}}
{"method":"editor.model_subdivision_preview","params":{"include_mesh":true}}
```

Use the current document's vertex indices. Duplicate UV-seam indices at the same welded
position address the same crease. Edges must be control-polygon edges, not the internal
diagonal of a recovered quad. Sharpness is a number from 0 through 64, or the string
`"inf"`. Zero clears a crease, 0.5 blends smooth and sharp rules, 1 holds the sharp rule
for one refinement step, 2 for two steps, and infinity persists. Two incident sharp
edges use the cubic crease rule; three or more select the corner rule. A single sharp
edge is a dart. Explicit vertex sharpness pins the vertex while sharp and also decays.

`editor.model_subdivision` accepts optional `enabled`, `level` (1–4), `boundary`
(`edges` or `edges_and_corners`), `uv_interpolation` (`linear` or `smooth_boundary`) and
`clear_creases`. Omitted fields preserve their values; an empty request returns the
current settings. The response contains `enabled`, `level`, `boundary`,
`uv_interpolation`, `edges`, `vertices`, `session_only`, `document` and `revision`.

`edges` uses the cubic boundary curve. `edges_and_corners` additionally holds vertices
incident on only one control face. UVs are face-varying: `linear` holds the existing UV
values and uses midpoint/centroid interpolation; `smooth_boundary` smooths chart
interiors while keeping chart boundaries linear. Geometry creases do not sharpen UVs.
Material slots follow each control face's children.

`editor.model_subdivision_preview` returns `level`, `quads`, `vertices`, `triangles`,
`mesh_hash` and `session_only`. `include_mesh: true` adds limit `positions`, `normals`,
`tangents` (xyz plus handedness +1), `uvs`, triangle `indices` and per-triangle
`materials`. Vertices are split per quad corner to preserve UV seams and separate
normals on either side of a hard crease. Tangents form a geometric orthonormal frame;
they are not UV derivatives or a normal-map tangent basis. Collapsed sectors have
zero directions. Repeated unchanged requests reuse the evaluated surface.

Setting creases or changing the modifier is one `editor.undo` / `editor.redo` step.
Preview queries require `read`; changing settings or sharpness requires `edit_scene`.
The cage, saved document and GLB export remain unchanged. These settings are session
only and reset when the cage is edited or the document is replaced. Save before closing
if the cage itself has edits; creases and the modifier cannot be saved in this release.
The viewport keeps cage picking and selection overlays while displaying the surface.

| Code | Condition |
|---|---|
| `model_no_document` | No polygon-modeling document is open. |
| `model_invalid_input` | Invalid level, sharpness, UV/boundary mode, index, non-edge crease, empty selection or non-manifold/degenerate control topology. |
| `model_limit_reached` | Generated quad-corner count exceeds the mesh budget. |

The kernel API is `regia_gen::subdivision::subdivide(&EditMesh, &SubdivisionOptions)`.
It also accepts levels 5 and 6 for convergence measurements. The editor limits previews
to level 4. Face recovery follows EditMesh's coplanar same-material triangle-pair rule;
an internal-diagonal UV seam keeps the two triangular control faces;
warped quads cannot be recovered from a triangle-only cage automatically. Evaluation
is synchronous and traced; a dense cage can take longer than a frame.
