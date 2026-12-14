# Polygon-modeling documents and GLB export (agents)

A polygon-modeling document is an editable triangle mesh with material slots and optional UVs (spec 127). The
[Modeling mode](modeling-mode.md) edits it in the viewport; these methods open a document, select and edit its
elements, close it, and export it as a mesh asset that re-opens to the same mesh and takes its place in the scene.

## `editor.model_new`

Opens a new document and makes it the editor's open document.

| Parameter | Meaning and default |
|---|---|
| `seed` | Required. `box`, `rounded_box`, `cylinder`, `annulus`, `tube`, `sweep_rounded_rect`, `from_asset`, `from_blockout` or `from_entity`. |
| `size` | Three positive finite full X/Y/Z extents in meters for a primitive seed; default `[1, 1, 1]`. |
| `asset` | Project-relative glTF or GLB path, required with `from_asset`. Positions, UVs and material slots are read; normals are recomputed. |
| `group` | Blockout group name, required with `from_blockout`. The group's brushes are evaluated now (the same result as its bake), with their material slots and without UVs. |
| `entity` | Scene entity (bits from `scene.query`) the document is linked to; required with `from_entity`, which reads the glTF or GLB file of the entity's `MeshSource`. With any other seed it only links. `editor.model_export { replace_entity }` swaps the linked entity's mesh. |
| `discard` | Replace an open document that has unsaved changes; default `false`. |

```json
{"method": "editor.model_new", "params": {"seed": "rounded_box", "size": [1.0, 2.0, 0.5]}}
```

```json
{"method": "editor.model_new", "params": {"seed": "from_entity", "entity": 4294967310}}
```

Returns `{ doc, vertices, triangles }`. `doc` is the session id of the open document; it changes every time a
document is opened. Opening a document is not an edit: it adds no undo entry, and the edits of the replaced document
no longer apply. The entity link lasts for the session; it is not saved.

## `editor.model_status`

No parameters.

```json
{"method": "editor.model_status", "params": {}}
```

Returns `{ doc, vertices, triangles, materials, revision, dirty, has_uvs, export, exporting, entity }`: `materials`
is the sorted list of material slots in use, `revision` grows on every mesh change, `dirty` says the mesh changed since
it was opened or saved, `export` is the path the document was last exported to (or `null`), `exporting` is the id of a
running export job (or `null`), and `entity` is the linked entity's bits (or `null`, also when it was removed).

## `editor.model_select`

Sets the selection. Selecting is not an edit and adds no undo entry.

| Parameter | Meaning and default |
|---|---|
| `mode` | Required. `vertex`, `edge` or `face`: the viewport's selection mode. |
| `add` | Add to the selection instead of replacing it; default `false`. |
| `vertices` | Vertex indices. |
| `edges` | Edges as `[a, b]` vertex index pairs. Any pair of vertices at the two welded positions names the same edge. |
| `faces` | Triangle indices. |
| `ring_of` | An edge `[a, b]`: its ring across the quads (the edges a loop cut through it would cut) joins the edge selection. |

```json
{"method": "editor.model_select", "params": {"mode": "edge", "ring_of": [0, 1]}}
```

Returns `{ mode, selected, stopped }`: `selected` is the size of the mode's set, and `stopped` is `true` when the ring
ended at an open boundary or a triangle face instead of closing (`null` without `ring_of`).

## `editor.model_edit`

Runs one edit on the open document as one undo step (`editor.undo` reverts it). Element lists left out take the
current selection: faces, edges or vertices (`transform` takes every vertex the selection touches; `uv_project`
without `faces` projects the whole mesh).

| `op` | Parameters |
|---|---|
| `extrude_faces` | `faces?`, `offset` `[x, y, z]` or `distance` along the faces' summed normal, `material?` for the side faces. |
| `extrude_edges` | `edges?` (open boundary edges), `offset` `[x, y, z]`, `material?`. |
| `bevel_edges` | `edges?`, `width` in meters, `segments?` (default 1), `material?`. |
| `loop_cut` | `edge` `[a, b]` hint, `t?` (position along each ring edge, default 0.5, single cut), `cuts?` (default 1). |
| `delete_faces` | `faces?`. |
| `delete_vertices` | `vertices?`; every triangle using one goes. |
| `transform` | `vertices?`, `matrix` (16 numbers, row-major) or `translate` `[x, y, z]`. |
| `plane_cut` | `normal` `[x, y, z]`, `offset` (a number, default 0): keeps the side where normal · p ≤ offset and caps the cut with `material?` (default 0). |
| `convex_intersect` | `planes`: a list of `{ normal, offset }` half-spaces kept; caps use `material?` (default 0). |
| `uv_project` | `faces?`, `mode` (`box` default, `x`, `y`, `z`), `scale?` (default 1), `uv_offset?` `[u, v]`. |

```json
{"method": "editor.model_edit", "params": {"op": "bevel_edges", "edges": [[0, 1]], "width": 0.05, "segments": 2}}
```

Returns `{ op, vertices, triangles, report }`. `report` is `{ cut_edges, stopped }` for `loop_cut` and `null` for the
other ops. Ops that renumber the mesh (bevel, loop cut, delete, plane cut, convex intersect) clear the selection; the
others keep it.

## `editor.model_close`

Closes the open document. Closing is not an edit and adds no undo entry; the closed document's edits stop applying.

| Parameter | Meaning and default |
|---|---|
| `discard` | Close a document that has unsaved changes; default `false`. |

```json
{"method": "editor.model_close", "params": {"discard": true}}
```

Returns `{}`.

## `editor.model_export`

| Parameter | Meaning and default |
|---|---|
| `out` | A new project-relative path under `assets/` ending in `.glb`; without it the export goes to a new file under `assets/models/`. An existing file is never replaced. |
| `replace_entity` | Swap the linked entity's `MeshSource` mesh to the exported file (its material stays); default `false`. Needs a linked live entity. |
| `collider` | Add a static triangle-mesh collider built from the exported triangles; default `false`. With `replace_entity` it goes on the linked entity; without it a new entity named `Modeled mesh` is spawned at the origin with the mesh and the collider. |

```json
{"method": "editor.model_export", "params": {"out": "assets/models/column.glb", "replace_entity": true, "collider": true}}
```

Returns `{ job }` immediately. Poll `agent.job_status { "job": "model:<n>" }` until `finished` is true. Success has
`state: "done"` and result `{ out, entity, triangles, collider }`: `entity` is the placed entity's bits, or `null`
when neither `replace_entity` nor `collider` was asked (the export only writes the asset). `editor.cancel_job { id }` or
`agent.job_cancel { job }` cancels it; a cancelled export writes no file and places nothing.

The export writes from the mesh as it was when the call ran: edits made while it runs go into the next export. It
writes a temporary file next to the target and publishes it without replacing an existing file, writes the asset's
`.meta` next to it with the default import settings and a new asset id, and records the path on the document
(`editor.model_status` `export`). When no edit happened while it ran, the document is saved (`dirty` is `false`).
Writing the asset is not an undo entry; placing it in the scene (the mesh swap, the collider, the new entity) is one
undo entry, and `editor.undo` restores the previous mesh source and collider.

### Autosave

While the document is dirty, the editor's autosave rewrites the file this document's own export created this session,
on the autosave interval, and marks the document saved. Before the first export, or for a file the document opened
but did not create (`from_asset`, `from_entity`), autosave writes nothing.

The file has one mesh with one primitive per material slot in use. The glTF material index equals the slot, and the
materials are named `slot <n>`, so the slots come back unchanged when the file is opened again. Each triangle has its
own three corners with the face normal, and `TEXCOORD_0` when the document has UVs.

### Round trip

`editor.model_new { "seed": "from_asset", "asset": <out> }` on an exported file gives back the same positions and UVs,
bit for bit, and the same triangles in the same slots, compared in welded form: corners at the same position and UV
are one vertex. Vertex sharing and normals are not kept (the export splits corners for flat normals and the reader
recomputes normals).

## Error codes

| Code | When |
|---|---|
| `model_no_document` | `editor.model_status`, `editor.model_select`, `editor.model_edit`, `editor.model_close` or `editor.model_export` with no open document. |
| `model_invalid_input` | An unknown seed or op, a bad `size`, `from_asset` without `asset`, `from_blockout` with a missing or empty group, `from_entity` with an entity without a glTF or GLB `MeshSource`, an asset that does not read, an open document with unsaved changes without `discard` (`editor.model_new`, `editor.model_close`), an empty document, an `out` that is not a `.glb` path under `assets/`, `replace_entity` without a linked live entity, a missing op parameter, or an edit the kernel refuses (a degenerate plane, a non-finite value). An export job whose file cannot be written, or whose entity was removed, fails with this code. |
| `model_bad_selection` | An index out of range, a pair that is not an edge, an empty element list (given or selected), or a `ring_of` that is a quad's diagonal. |
| `model_bevel_too_wide` | A bevel `width` flips an adjacent face. |
| `model_cut_not_closed` | A plane cut or convex intersection whose cut does not close, so it cannot be capped. |
| `model_limit_reached` | A seed, asset or edit would pass the document limits, or a ring is longer than 16384 faces. |
| `model_skinned_refused` | A `from_asset` asset has skinning or morph targets. |
| `model_existing_file` | A file already exists at `out`, at the call or when the export publishes. |
| `model_job_busy` | An export is already running (`editor.model_export`, `editor.model_new`, `editor.model_close`). |
| `path_outside_project` | `out` or `asset` leads outside the project. |
| `F0003` | No file at `asset`. |

## Worked example: arcade column

This headless sequence builds a column from a rounded box base (one loop cut, a four-edge bevel, a top-face extrude
with material slot 1, a plane cut with cap slot 2, planar UV projection) and exports it with a static triangle-mesh
collider (`910` triangles, welded BLAKE3 hash `af332e76f9a5ffb45d6cc0f6ee544b4d416fa564b88d938395b1d307680e6ee4`):

```json
{"method": "editor.model_new", "params": {"seed": "rounded_box", "size": [1.0, 2.0, 1.0]}}
{"method": "editor.model_edit", "params": {"op": "loop_cut", "edge": [1, 2], "t": 0.5, "cuts": 1}}
{"method": "editor.model_edit", "params": {"op": "bevel_edges", "edges": [[0, 1], [9, 10], [2, 486], [11, 487]], "width": 0.01, "segments": 1}}
{"method": "editor.model_edit", "params": {"op": "extrude_faces", "faces": [316, 317, 318, 319, 320, 321, 322, 323, 324, 325, 326, 327, 332, 333, 334, 335, 336, 337, 338, 339, 340, 341, 342, 343, 348, 349, 350, 351, 352, 353, 354, 355, 356, 357, 358, 359, 364, 365, 366, 367, 368, 369, 370, 371, 372, 373, 374, 375, 380, 381, 382, 383, 384, 385, 386, 387, 388, 389, 390, 391, 396, 397, 398, 399, 400, 401, 402, 403, 404, 405, 406, 407], "offset": [0.0, 0.35, 0.0], "material": 1}}
{"method": "editor.model_edit", "params": {"op": "plane_cut", "normal": [0.0, 1.0, 0.0], "offset": 1.15, "material": 2}}
{"method": "editor.model_edit", "params": {"op": "uv_project", "mode": "x", "scale": 1.0}}
{"method": "editor.model_export", "params": {"out": "assets/models/arcade_column.glb", "collider": true}}
```

## Tests

`cargo test -p regia_editor --lib modeling_export`: `model_export_job_publishes_a_glb_that_reopens_in_welded_form`,
`model_export_refuses_existing_files_bad_paths_and_a_second_job`, `model_export_cancel_publishes_nothing`,
`model_new_and_status_refusals`, `model_export_replace_entity_swaps_mesh_source_in_one_undo_step`,
`model_export_collider_entity_has_document_triangles`, `model_export_writes_a_meta_sidecar_and_marks_the_document_saved`,
`model_autosave_writes_only_this_documents_export`, `model_close_refuses_dirty_unless_discard`,
`model_select_validates_and_walks_rings`, `model_edit_ops_are_one_undo_step_each`,
`model_export_form_starts_job_and_records_refusal`, `model_new_from_entity_and_from_blockout`.
`cargo test -p regia_asset_pipeline --test modeling_document`: `model_export_round_trips_in_welded_form`,
`model_export_writes_one_primitive_per_slot_with_flat_normals`,
`model_export_refuses_an_empty_or_invalid_document_and_bad_paths`. Through the agent dispatcher:
`cargo test -p regia_editor --test polygon_modeling_agent`
(`polygon_modeling_methods_export_and_reopen_through_the_dispatcher`,
`polygon_modeling_select_edit_close_through_the_dispatcher`,
`arcade_column_script_round_trips_and_pins_welded_hash`).
