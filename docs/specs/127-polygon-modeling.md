# Spec 127 — In-editor polygon modeling, blockout-first (`regia_gen::edit`, `regia_editor`)

Written from Regia's own design, the engine's existing specs and public sources (§ 17). Plan item: v0.8 editor
wave 2, item E-14, UI-parity row P-232 (ADR-7752: "in-editor polygon modeling … the CSG blockout of 3240 covers
the greybox case only"). Status: specified, not built. Every `editor.model_*` name in this spec is a planned
name; the building lane sets the final name and records it on its agent page and in `book/COVERAGE.md`.

## 1. Need and scope

The editor can place and transform meshes, and ADR-7809's blockout brushes can combine primitive solids into a
greybox and bake it to a mesh. What is missing is the step after greyboxing: taking that box-heavy shape (or any
imported mesh) and *pulling it into form* — select a face and extrude it, chamfer an edge, slice the shape with a
plane, add an edge loop where a wall meets a floor — without leaving the editor for an external digital content
creation tool.

This spec defines **polygon modeling, blockout-first**: direct editing of a triangle mesh document with vertex,
edge and face selection; extrude, bevel and loop cut; plane cuts and convex intersections through `regia_gen`;
undo on the editor's shared stack; UV projection and preservation; and export through the existing mesh pipeline
as an ordinary glTF source. It is for level and prop shaping at blockout fidelity, not for character art:

- **In scope**: the four named tool families (extrude, bevel, loop cut, boolean-by-plane), selection, transform
  of the selection, delete, UV projection and retention, single-channel UV0, per-face material slots (0..255),
  snapshot undo, agent-protocol surface, headless operation, export to `.glb` and re-import, a documented
  sample, measured op costs.
- **Out of scope (§ 18)**: boolean union/subtract of two arbitrary solids (still the brush CSG of ADR-7809),
  automatic UV unwrapping, an interactive UV editor, sculpting, subdivision surfaces, retopology, multi-user
  modeling (spec 67 § 10 keeps graph editing single-user; the modeling document is the same), persistent
  construction history across sessions (§ 13), and vertex bevel.

Everything here is desktop-editor work plus one cross-platform kernel module. No runtime crate gains a
dependency on any editor or pipeline crate.

## 2. What exists (at `07fe7e6e76`)

| Piece | Where | Notes |
|---|---|---|
| Extrude-with-bevel of 2D profiles, lathe, plane clip with cap, convex intersection, planar/box UV projection, rounded primitives, ear-clipping triangulation | `regia_gen` (ADR-7240, ADR-7280, ADR-8044) | Deterministic to the bit; `mesh_hash`/`mesh_stats`/`image_hash` pins; limits `MAX_VERTICES` 4 M, `MAX_RING_POINTS` 4096, `MAX_SEGMENTS` 1024 |
| Brush blockout: `BlockoutBrush`, bounded polygon-BSP CSG (`csg.rs`), background preview, bake to `.glb` + placed `MeshSource` in one undo step | `regia_editor` (ADR-7809) | Bake refuses existing files; material slots become glTF primitives; optional static triangle collider |
| GLB writer (the `GlbScene`/`GlbPrimitive` builder of `gltf_write` is crate-private; the editor-callable path is `generated_mesh_export::generated_mesh_glb` over a `GeneratedMesh`, then `scene_export::write_glb` — the blockout bake's route; positions, normals, UV sets, colors, materials, morph targets) | `regia_asset_pipeline` (ADR-1602 lineage) | One binary chunk, 4-byte-aligned views |
| Mesh cook: vertex streams, meshopt, LODs, submesh material slots | spec 12 § 7.2 | UV0 stored `f16×2`; one UV channel; lightmap UV2 lives in `.flmap` |
| Ray picking: ray–triangle, per-mesh BVH, skinning-aware | `regia_pick` | The editor keeps the GPU id buffer and owner mapping |
| Undo: `EditorCommand` (`apply`, `merge`, `description`) on the shared `UndoStack`; transaction groups | spec 19 § 1 | Scene-level property test already proves byte-identical full-undo |
| Mesh viewer overlays, import-settings Apply as worker job | ADR-7469, ADR-7664 | Wireframe/normal-style overlays over an asset render |
| Workspace modes (World, Terrain, 2D tiles, Animation, UI design) | ADR-8197 | Session-scoped mode selection; no document shape change |

Nothing exists yet for: an editable mesh document with selection, face/edge extrude, edge bevel, loop cut,
selection-restricted UV projection, or a modeling agent surface.

## 3. Principles

1. **Determinism first.** The kernel (`regia_gen::edit`) follows `regia_gen`'s rules: only `+ − × ÷`, `sqrt`,
   comparisons and the engine's platform-independent `regia_core::math::det::sin_cos`; fixed iteration orders;
   no hash-map iteration on output paths; every op is reproducible to the bit on every platform. Tests pin
   outputs with the existing `mesh_hash`.
2. **One code path.** A panel control, the palette command, the viewport gesture and the agent method call the
   same kernel op through the same editor function (spec 19 § 10 rules).
3. **The kernel knows nothing about the editor.** All geometry lives in `regia_gen::edit` as pure
   functions over an owned `EditMesh`. The editor owns documents, selection, gizmos, jobs, agent surface and
   undo. The kernel builds on every platform; the editor ships desktop-only.
4. **Bounded work.** Every op has a documented refusal (`GenError::TooLarge` and op-specific errors) instead of
   an unbounded job. Anything that runs per frame and may cost > 0.1 ms carries a `tracing` span. A closed or
   idle modeling panel does no per-frame work (counted tests, the editor's `idle_repaint` pattern).
5. **No new format (§ 13).** The mesh document exchanges as glTF; the session history is editor state.
6. **Tests before UI.** Each op ships with unit tests of its invariants (counts, closedness, hashes) and the
   editor layers with headless tests; the agent suite drives the whole surface headlessly. No golden images:
   geometry checks are analytic (volumes, counts, bounds, hashes).

## 4. The edit mesh document

```rust,ignore
/// A triangle-mesh document for polygon modeling (spec 127 § 4). Pure data; all ops are free functions.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EditMesh {
    /// Vertex positions in object space, metres. `u32` indices refer to these.
    pub positions: Vec<[f32; 3]>,
    /// Per-vertex UV0. Empty means "no UVs yet"; ops that need UVs fill them first.
    pub uvs: Vec<[f32; 2]>,
    /// Triangles as index triples, counter-clockwise outside.
    pub triangles: Vec<[u32; 3]>,
    /// Material slot per triangle (0..255), like the blockout brushes.
    pub materials: Vec<u32>,
}
```

Rules:

- Normals are **derived**, never stored: preview and export call the existing flat-normal builder; the cook
  rebuilds MikkTSpace tangents itself (spec 12 § 7.2). This keeps undo snapshots small and honest.
- Limits: `positions.len() <= regia_gen::MAX_VERTICES` (4 M), `triangles.len() <= 2 * MAX_VERTICES`,
  `materials.len() == triangles.len()`, every index `< positions.len()` and every value finite. An op that
  would exceed a limit fails with `GenError::TooLarge` and changes nothing.
- **Connectivity is a view, not state.** `edit::connectivity(&EditMesh)` returns a directed-edge table built
  from bit-exact welded positions (`regia_gen`'s existing `weld_key`): per directed edge — the opposite edge,
  the next/previous edges around a face — plus per-vertex fan starts and boundary loops. O(t) build, rebuilt on
  demand per op; the editor caches it per document revision and invalidates it on every edit. Derived from
  Campagna et al.'s directed edges (§ 17) with the weld rules of `regia_gen::clip`'s cut points (both
  neighboring triangles compute the same cut bits).
- **Selection** is an editor-side set (`vertices: BTreeSet<u32>, edges: BTreeSet<(u32,u32)>` stored with the
  lesser index first, `faces: BTreeSet<u32>`) plus a mode `Vertex | Edge | Face`. Selection is session state:
  never saved, never on the undo stack except as the before/after payload of an edit command (an op consumes
  and re-emits it, so undo restores what was selected when the edit was made).

## 5. Operations (`regia_gen::edit`)

All ops are `fn (&EditMesh, …) -> Result<EditMesh, GenError>`: pure, allocating a fresh mesh, never mutating
input, leaving the input unchanged on error. Face selection inputs are `&[u32]` triangle indices; edge inputs
are `&[(u32, u32)]` welded vertex pairs; vertex inputs `&[u32]`. Every op copies per-triangle materials to the
new triangles it derives from and assigns the op's `material` parameter (default: the source triangle's slot)
to genuinely new faces (bridge and cap faces). UVs follow § 7. Errors use the existing `GenError` set
(`InvalidInput`, `TooLarge`, `BevelTooWide`, `CapNotClosed`; this spec adds no variant); messages stay
lowercase ASCII with `_`.

### 5.1 `extrude_faces(mesh, faces, offset: [f32; 3], material: Option<u32>)`

The standard "pull a face region out" (public workflow behavior, § 17): the selected faces' vertices that lie
on the region's **boundary loop** are duplicated; the boundary vertices of the kept region stay, the duplicates
move by `offset`, the selected faces are re-indexed onto the moved duplicates, and each boundary edge gets a
side quad (two triangles) bridging old and new positions. Interior vertices of the region move with it (they
are not duplicated).

- Acceptance invariants: watertight in → watertight out (`mesh_stats.watertight`); vertices grow by exactly the
  boundary loop length `L`; triangles grow by exactly `2L`; the moved region's bounding box is the source
  region's translated by `offset`, bit for bit; a cube (8 V / 12 T) extruding one whole face by `h` yields
  12 V / 20 T and a `2h`-tall box whose hash the test pins.
- Errors: `invalid_input` (non-finite offset, empty or out-of-range selection); `TooLarge`. Disjoint selected
  regions are supported: each region boundary is walked independently.
- **v0.8 refusal (accepted ADR-11278):** regions or boundary loops meeting only at a single
  welded position are pinched and return `GenError::InvalidInput` before any geometry changes;
  the input mesh stays byte-identical. Position-welded topology cannot represent the required
  side walls as manifold: their old-to-translated edges coincide even with separate indices.
  The success invariants above apply to accepted selections. Explicit sheet topology is queued
  for v0.9 work item `v09-pmodel-sheet-topology`, which must restore the original pinch success tests.

### 5.2 `extrude_edges(mesh, edges, offset, material)`

**Boundary-edge extrude** only: each selected boundary edge is swept by `offset` into a quad, chaining at
shared boundary vertices (the standard "lip"/flange). Interior edges are refused (`invalid_input` with the
first offending edge in the message), because an interior edge extrude is a topology change the blockout scope
does not need (project question Q2, § 20).

- Invariants: triangle count grows by `2 × selected edges`; each selected boundary edge becomes interior, and
  each maximal chained run of selected edges adds exactly two new boundary side edges at its ends (zero for a
  fully-selected closed boundary loop; with no two selected edges sharing a vertex that is `2 × selected
  edges`); a closed mesh is refused (`invalid_input`, `closed mesh` in the message).
- Errors: as § 5.1. Pinched boundary runs that meet at one welded position are refused with
  `GenError::InvalidInput` before any geometry changes; the input mesh stays byte-identical
  (accepted ADR-11278). A valid chained run stays within one triangle fan at each shared vertex;
  distinct runs cannot share a welded vertex. Coincident side edges cannot be manifold in the
  position-welded topology model. The invariants above apply to accepted selections; v0.9 change
  `v09-pmodel-sheet-topology` owns the sheet representation and restoration of pinch success.

### 5.3 `bevel_edges(mesh, edges, width: f32, segments: u32, material)`

Chamfer/round along selected edges, one quad strip per edge per segment, in the same miter mathematics as
`regia_gen::extrude`'s cap bevel (§ 17): each selected edge is removed; its two endpoints are pulled along the
miter of their adjacent face normals over a quarter circle of radius `width` sampled at `segments` steps
(`segments = 1` is a plain chamfer; the miter direction `(n1 + n2) / (1 + n1·n2)` and the quarter-circle points
`(w(1 − cos θ), w sin θ)` come from the deterministic `sin_cos`).

- Shared endpoints between adjacent selected edges weld into one corner ring (a vertex where `k` selected edges
  meet produces `k × segments` corner vertices chained around the corner) — the spec pins the *counts*, not the
  corner layout: every originally selected edge is gone, replaced by exactly `segments` strips; the new-vertex
  count is `2 × segments` per selected edge, minus shared rings plus corner rings (`selected_edges × 2 ×
  segments` only when no two selected edges share an endpoint) — the test asserts the closed-form
  count for the single-edge and co-planar-chain cases and the watertight/hash properties generally).
- Invariants: watertight in → watertight out; volume strictly decreases for a closed input whose selected edges
  are all convex (chamfer removes material; a reflex edge's chamfer can add it: the test asserts
  `volume_after < volume_before` on a cube, with both volumes by the divergence
  theorem over triangles, deterministic order); a `width` that flips any adjacent face (miter reverses) is
  `GenError::BevelTooWide` (reusing the existing variant, its `ring` field 0 for mesh edges; the message names
  edge and width); `segments` in `1..=64` else `TooLarge`.
- Errors: as § 5.1 plus `bevel_too_wide`.

### 5.4 `loop_cut(mesh, edge: (u32, u32), t: Option<f32>, cuts: u32, material)`

Starting from the hint edge, walk the **quad ring**: hop from an edge to the opposite edge of its quad face
(the connectivity view's opposite-edge link), collecting ring edges until the walk returns to the start, hits a
boundary, a triangle or an n-gon (> 4 sides after welding — only triangles exist in `EditMesh`, so "quad" means
two co-planar-welded triangle pairs; the walk operates on welded face loops, faces of any size as built by
`connectivity`). Insert `cuts` (1..=8) new edge loops: with `cuts = 1`, at parameter `t` when `t` is `Some`,
else at the midpoint; with `cuts > 1`, evenly spaced over each crossed edge — and `t` must then be `None`
(else `invalid_input`; the tool flow of § 8 places one cut at the pointer and adds more only evenly spaced),
measured along each crossed edge. New vertices interpolate position and UV linearly (exact `f32` midpoint math
for `t = 0.5`).

- If the ring terminates early (boundary or non-traversable face), the cut applies to the traversed part and
  the returned `LoopCutReport { cut_edges: u32, stopped: bool }` says so — the editor shows the stop, it is not
  an error. Ring walk bound: 16 384 faces (`TooLarge`).
- Invariants: watertight preserved; each traversed face gains `cuts` new boundary crossings; a cube with one
  ring at `t = 0.5`, `cuts = 1`: 8 → 12 vertices, 12 → 20 triangles (each of the 4 ring quads splits into 2);
  the new loop's edges are all boundary edges of the two resulting ring bands.
- Errors: `invalid_input` (hint edge absent, `t` outside `[0,1]`, non-finite, `Some(t)` with `cuts > 1`),
  `TooLarge`.

### 5.5 `delete(mesh, what: DeleteSelection)`

`DeleteSelection` is `Faces(Vec<u32>) | Vertices(Vec<u32>)` — deleting faces keeps every still-referenced
vertex; deleting vertices removes their incident triangles first. No dissolve, no collapse (§ 18). Invariants:
no dangling index; `materials` stays parallel; a deletion that would empty the document is refused
(`invalid_input`, `empty document`).

### 5.6 `transform_selection(mesh, vertices: &[u32], m: [f32; 16])`

Applies a row-major `Mat4` to the selected positions only (translation, rotation from `sin_cos`, uniform or
per-axis scale; the editor's gizmo builds the matrix exactly like its transform handles). Unselected positions
are **bit-identical** after the op (the test asserts equality of the untouched prefix hash). Errors:
non-finite matrix, out-of-range vertices, result above `MAX_VERTICES` never applies (same count) but a
non-finite result position is `invalid_input`.

### 5.7 `plane_cut(mesh, plane: Plane, cap_material: u32)`

Exactly `regia_gen::clip(mesh_as_cpu_mesh, plane, cap = true)`, re-indexed into `EditMesh`, with the cap
triangles' material set to `cap_material` (the blockout parity: cut faces keep the cutter's slot). Errors are
`clip`'s (`invalid_input` plane, `CapNotClosed`). Invariants: watertight in → watertight out (or
`CapNotClosed`); both halves of a cube cut at its center have equal volumes (deterministic divergence-theorem
volumes, equal to 8 decimals of the f32 sum order).

### 5.8 `convex_intersect(mesh, planes: &[Plane], material: u32)`

Exactly `regia_gen::intersect_convex` re-indexed; the intersection's new faces keep `material` (one
slot for all planes' cap faces, the § 5.7 parity). This and § 5.7 are the whole v0.8 "boolean via `regia_gen`
where it exists" surface: plane cuts and convex intersections exist; union/subtract of two solids do not
(§ 18, Q3).

### 5.9 Seeding (editor-side, no kernel change)

A new document seeds from `regia_gen` primitives that already exist: `box` (`rounded_box` with radius 0),
`rounded_box`, `cylinder`, `annulus`, `tube`, `sweep_rounded_rect` (meshkit, ADR-8044), each with `segments`
chosen so the seed is under 4 096 triangles. A "from blockout" seed runs the existing bake evaluation
(ADR-7809) into a document instead of a file. A "from asset" seed loads an imported glTF's `CpuMesh`
(positions, UV0, submesh-per-primitive material slots; skin and morph targets are refused —
`model_skinned_refused` — because an edited skinned mesh cannot round-trip this wave).

## 6. Undo and documents (editor)

- The open document is one `ModelingDocument` resource on the edit world: the `EditMesh`, its connectivity
  cache, the selection, the seed provenance (where it came from), a dirty flag and a revision counter.
- Every edit — panel control, palette command, viewport gesture, agent call — is one `ModelEdit` command on the
  shared `UndoStack`: it stores the before/after `EditMesh` (each in an `Arc`, so a chain of edits shares
  unchanged snapshots) and the before/after selection. `merge` coalesces consecutive
  `transform_selection`/gizmo drags on the same selection into one entry (the `SetTransform` pattern);
  `description` is the op name with its count ("extrude faces ×3"). This is **snapshot undo**, deliberately:
  inverse functions double the kernel's error surface, snapshots make the property test in § 13.3 possible and
  the memory bound below keeps them honest.
- Snapshot budget: 512 MiB summed over retained undo entries of all modeling documents (a
  `MODEL_SNAPSHOT_BUDGET` const); when exceeded, the oldest modeling entries drop off the bottom of the stack
  (the stack already bounds total entries; this bounds bytes) and the History panel marks the truncation.
  A refusal is never needed: dropping oldest undo memory is an editor degradation, not data loss — the document
  itself is untouched.
- Autosave: while a document is dirty, the editor's autosave writes the current `EditMesh` to the same `.glb`
  target the export uses, under `assets/` only after the first explicit export (before that, the document has
  no file; a crash reopens an empty document, noted in the panel). Autosave never overwrites a file the user
  did not create from this document (the bake's existing-file refusal applies).

## 7. UVs

- One channel, UV0, `f32` in the document; the cook quantizes to `f16` (spec 12 § 7.2) and that is accepted
  loss (the source `.glb` keeps `f32`).
- **Preservation**: every op keeps existing UVs on untouched vertices, copies them on duplicated vertices, and
  linearly interpolates them on cut/weld points (the `clip` cut-point rule; § 5.4's loop interpolation).
- `uv_project(mesh, faces: Option<&[u32]>, mode, scale, offset)` — the selection-restricted form of
  `regia_gen::uv_planar`/`uv_box` (same axis projection, tie order X < Y < Z, same split rule; the restriction
  only rewrites the selected triangles' vertices, splitting a shared vertex when one triangle projects and its
  neighbor does not). `scale > 0` finite. Whole-mesh projection passes `None`.
- The modeling panel draws the selection's UV0 wireframe in a corner readout (theme-token lines on a checker
  backdrop) so a projected UV set is inspectable; there is no interactive UV editing this wave (§ 18, Q4).

## 8. Viewport interaction (editor)

- **Modeling workspace mode** (an ADR-8197 mode): selects the modeling tool palette and panel. The mode is
  session state (no layout or document shape change). Modeling opens from the palette/agent on a seed (§ 5.9)
  or an existing entity's mesh.
- **Selection**: click selects the nearest vertex / edge / face center within a pick radius (radius in pixels,
  scaled by `appearance.ui_scale`); the edge test is ray-to-segment distance, the vertex test a depth-tested
  screen-space projection, faces go through `regia_pick`'s ray cast against the document's preview mesh. Shift
  extends, Ctrl removes; double-click on an edge selects the whole ring the loop-cut walk would traverse
  (§ 5.4's walk, `stopped` honored). Box select in the panel's select mode. Selected vertices draw as theme
  accent dots, edges as accent lines, faces as a translucent accent fill — theme tokens only, never fixed
  colors.
- **Tools**: Extrude (drag along the face normal or a typed distance), Bevel (drag the width or type it,
  `segments` in the panel), Loop Cut (hover previews the ring walk and the cut line; click places it at the
  pointer's `t` along the crossed edge; scroll or the panel sets `cuts`), Move/Rotate/Scale on the selection
  through the existing handle tool (one undo entry per drag). Escape cancels a preview; each tool's numeric
  fields are keyboard-reachable (Tab order, the editor's numeric-field rules).
- **Per-frame bounds**: with no document open or the panel closed, the mode does no per-frame work (counted
  `idle_repaint` test adds zero). Picking runs on pointer events only. The preview mesh rebuilds at most once
  per committed edit (§ 9). The wireframe overlay rebuilds only when the document revision changes.

**As built (work item `v08-pmodel-viewport`, ADR-10879, proposed).** `regia_editor::modeling`; mode id `modeling`, chosen
with `editor.workspace_set { mode }` (no built-in workspace). In the mode the tools keep the editor's gizmo letters
(Q / W / E / R) and take Ctrl+E / Ctrl+B / Ctrl+R for extrude / bevel / loop cut; the gizmo is a pivot drag that
records one `transform_selection` per drag. Edges pick by projected-segment distance in pixels. Not built here: the
ring double-click, box select, the UV readout and the worker preview.

## 9. Preview and jobs

Under 65 536 vertices, an edit rebuilds the preview `CpuMesh` synchronously on the edit frame (flat normals,
one submesh per material slot) — budgeted at 8 ms for a 20 k-triangle document, with a `tracing` span
(`regia_editor::model_preview`). Above that, or for plane cuts and exports, the work goes to a cancellable
`WorkerJob` (the blockout pattern): immutable input snapshot, result published only if the document revision
still matches, one job at a time per document, `editor.model_export` returns `{ job }` and the caller polls
`agent.job_status` (`model:<n>`), `editor.cancel_job` cancels. A worker result for a superseded revision is
discarded.

## 10. Export to the mesh pipeline

1. The export job writes the document through `regia_asset_pipeline`'s GLB writer by the blockout bake's route
   (`generated_mesh_export::generated_mesh_glb`, then the bake's JSON pass over the produced GLB) as **one
   primitive per material slot** (named neutral materials, exactly the blockout bake's slots-to-primitives
   rule), positions, flat normals, UV0 when present. Refuses an existing file (the bake rule); `out` defaults to a unique
   `assets/models/` path; the path must stay inside `assets/`.
2. The file lands as an ordinary glTF source with a `.meta` of import-settings defaults (no `keep_cpu_data`:
   CPU retention is a runtime `LoadSettings` flag, and the § 10.3 collider is a component built from the
   document at export time, like the blockout bake — neither is an import setting). The cook (spec 12 § 7.2)
   does meshopt, LODs and submeshes unchanged — no pipeline change.
3. Optional `replace_entity`: in one shared undo step, the seeding entity's `MeshSource` swaps to the new asset
   (the blockout bake parity). Undo restores the previous source; the asset file stays (redo and other
   references keep working). Optional `collider`: a static triangle-mesh collider preserving cavities.
4. Round trip: exporting and re-importing a document must reproduce positions and UVs bit for bit (`f32` in
   glTF; the round-trip test compares hashes of `EditMesh::from_cpu_mesh(import(export(doc)))`) — with the
   documented exceptions that per-primitive vertex sharing is not preserved (re-imported indices may differ;
   the test compares welded forms) and normals are rebuilt.

## 11. Agent surface

One surface, headless-complete (Rule 8): `book/agents/polygon-modeling.md`, a `book/COVERAGE.md` row in the
method table, error codes lowercase ASCII `a-z0-9_`. Methods (planned names):

| Method | In (required / optional) | Out |
|---|---|---|
| `editor.model_new` | `seed` (`box`, `rounded_box`, `cylinder`, `annulus`, `tube`, `sweep_rounded_rect`, `from_blockout` group name, `from_asset` asset id) / `size` | `{ doc, vertices, triangles }` |
| `editor.model_status` | — | `{ doc, vertices, triangles, materials, revision, dirty, has_uvs }` |
| `editor.model_select` | `mode` (`vertex`, `edge`, `face`) / `add: bool`, `edges`/`faces`/`vertices`, `ring_of` (edge hint: select the § 5.4 walk) | `{ selected }` |
| `editor.model_edit` | `op` (`extrude_faces`, `extrude_edges`, `bevel_edges`, `loop_cut`, `delete_faces`, `delete_vertices`, `transform`, `plane_cut`, `convex_intersect`, `uv_project`) + the op's parameters of § 5 | `{ vertices, triangles, report }` |
| `editor.model_export` | / `out`, `collider: bool`, `replace_entity: bool` | `{ job }` → poll `agent.job_status` (`model:<n>`); result `{ out, entity, triangles, collider }` |
| `editor.model_close` | / `discard: bool` | `{}` (refuses a dirty document unless `discard`) |

Every method is one undo step (except status/select/view-only). Error codes: `model_no_document`,
`model_bad_selection`, `model_invalid_input`, `model_bevel_too_wide`, `model_cut_not_closed`,
`model_limit_reached`, `model_skinned_refused`, `model_existing_file`, `model_job_busy`. All lowercase
`a-z0-9_`; each is documented on the book page with the condition that raises it.

## 12. Formats

**No new source format, and no existing format changes** (ADR-10315):

- The mesh exchange is **glTF 2.0**, already a frozen neutral source (spec 12 § 4a, row 1) — the exporter
  writes it, the importer reads it, the cook consumes it. Nothing in any frozen layout changes: `SceneFile`,
  `MeshSource`, `PrimitiveShape`, the cooked mesh, `.meta` — all untouched. The modeling document, selection
  and undo history are editor session state (like the graph editors', spec 67 § 10), persisted nowhere.
- Consequence: **construction history does not survive a session.** Re-opening an exported model gives a static
  mesh you can keep editing, not the recipe that built it. That is the blockout-first scope. Persisting history
  would need a new frozen format, which only batch 3 (v0.8) or the additive batch 4 at the v0.9 freeze can take
  (ADR-10625 point 1), and that trade is a project decision
  (Q1, § 20) taken deliberately rather than by accident.

**As built (work item `v08-pmodel-document`, ADR-10789, proposed).** The plan's format change for this feature froze the
document's *saved* mesh state as a new batch-3 family instead of leaving it unversioned: `.model.ron`
(`modeling-document` v1; `regia_asset_pipeline::modeling_document`, [`docs/formats/model-ron.md`](../formats/model-ron.md))
holds the `EditMesh`, the seed provenance and the last export path. Selection, undo history and construction history
stay unsaved, so Q1's answer stands; the exported `.glb` stays the only file the cook reads.

## 13. Determinism, tests and acceptance

Per lane (TESTS FIRST — each named test fails on the change's base):

1. **Kernel unit tests** (`regia_gen`, module `edit`): per op, the § 5 invariants — count identities (closed
   forms for the cube cases), watertight preservation, volume direction (bevel), bit-exact untouched vertices
   (transform), `mesh_hash` pins for the three canonical documents (cube, cut cube, beveled cube) generated by
   fixed op sequences, and every error path (each `GenError` variant reachable by a documented input).
   Property test: 1 000 seeded random legal op sequences over a seeded cube, asserting after every step the
   document validates (limits, finite, indices) and connectivity builds; a fixed seed keeps it reproducible.
2. **Connectivity tests**: opposite/next/prev links on a tetrahedron and a cube (all counts closed-form);
   boundary loops of a plane-cut box equal the cap loops `clip` produced.
3. **Document/undo tests** (`regia_editor`): random legal op sequences then full undo returns a byte-identical
   document (the scene property-test pattern); `merge` coalesces drags; snapshot budget drops oldest and marks
   History; dirty-flag and `model_close` refusal; the autosave tick (a called function, no wall-clock) writes
   nothing before the document's first explicit export and never overwrites a file this document did not
   create.
4. **Selection/picking tests**: headless pointer-event sequences through the panel's input path (the counted
   `canvas_keys` pattern); pick radius honors `ui_scale`; double-click ring selection equals the walk's edge
   set on a cube and a cut cube.
5. **Export round-trip test**: seed → fixed op script → export → import → welded-form hash equality; existing
   file refused; `replace_entity` undo/redo; collider entity exists with the right triangle count.
6. **Agent suite**: every § 11 method called in the agent test harness (headless editor), each error code
   raised and asserted at least once; `book/agents/polygon-modeling.md` exists and mentions every method;
   `book/COVERAGE.md` row inside the method table (the cross-cutting coverage tests stay green).
7. **Idle test**: closed panel / no document → zero per-frame work (counter).

No golden images anywhere; geometry acceptance is analytic. No wall-clock asserts: perf is recorded, not
asserted, in tests (§ 14).

## 14. Performance (measured, not asserted)

Recorded by the building lanes on the named hosts into `docs/perf-log.md`, one row per op, reference document
"arcade column" (§ 15): extrude of a 1 000-face region, edge bevel of 500 edges (`segments` 1 and 4), loop cut
over a 64-face ring, plane cut of a 20 k-triangle document, `uv_box` over 20 k triangles, preview rebuild of a
20 k-triangle document, export of 20 k triangles. Budgets (advisory bars for the perf row, failures recorded
for a project ruling, never a lowered test): op ≤ 50 ms, plane cut ≤ 100 ms, preview ≤ 8 ms, export ≤ 2 s on
the desktop reference host (the test machine's CPU class). Every op and the preview rebuild carry `tracing` spans.

## 15. Sample

`samples/modeling` (or the editor samples home, wherever spec 61 keeps them): the "arcade column" — a rounded
box base, one loop cut, a four-edge bevel, a top-face extrude, a plane cut, planar UV projection, one material
slot change, export — expressed as a headless agent script (`model_*` calls only) plus a unit test that runs it
and pins the exported GLB's triangle count and welded hash. The book page reproduces the same script.

## 16. Platforms

- `regia_gen::edit`: pure Rust, `#![forbid(unsafe_code)]` like the crate, builds and unit-tests on Linux,
  Windows and Android aarch64 (the standard lane checks: `cargo ndk -t arm64-v8a check -p regia_gen` and the
  Windows cross-check). Determinism makes the aarch64 host-run hash equality a real test, not a formality.
- `regia_editor` surface: desktop; verified on Linux (build host) and Windows (cross-check builds); Android
  `check -p regia_editor` must stay green (workspace rule); nothing ships to Android.
- macOS: a shipping platform per AGENTS § 1.10 (ADR-8821; `crates/regia_platform/src/platform/macos.rs`); the Mac pass gates (`06` § 22a).

## 17. Provenance (for the build changes' `docs/provenance.md` rows)

| Algorithm / design | Public source |
|---|---|
| Directed-edge connectivity (opposite/next/prev, boundary loops) over welded triangles | L. Campagna, L. Kobbelt, H.-P. Seidel, "Directed Edges — A Scalable Representation for Triangle Meshes", *Computational Geometry* 13(1), 1999 |
| Plane cut, convex intersection, cut-point weld and cap rules | I. E. Sutherland, G. W. Hodgman, "Reentrant Polygon Clipping", CACM 17(1), 1974 (the basis of `regia_gen::clip`, ADR-7240) — reused, not reimplemented |
| Miter bevel geometry (miter vector, quarter-circle inset) | Textbook polygon offsetting by miter joins, as already cited for `regia_gen::extrude` (ADR-7240): Aichholzer et al., "A Novel Type of Skeleton for Polygons", J. UCS 1995, for the excluded topology events |
| Face/edge extrude with bridge strips; loop-cut ring walk over opposite edges; delete/transform | [class: public-documentation] Workflow only, no text copied, no code read: the *Blender Reference Manual* (Blender Foundation, public user documentation of a DCC tool under CC-BY-SA 4.0, https://docs.blender.org/manual/en/latest/), chapter Modeling › Meshes, the user-facing pages for extruding faces (Editing › Face › Extrude Faces), beveling edges (Editing › Edge › Bevel Edges) and the loop cut tool (Tools › Loop Cut), read for what each operation *does* from the user's view (a face region lifted with side strips, an edge replaced by an inset strip of `segments`, a ring of edge loops across a quad ring) + own construction; mesh-operation background: Botsch, Kobbelt, Pauly, Alliez & Lévy, *Polygon Mesh Processing*, AK Peters, 2010. The application's source is GPL and is never read (§ 3.2) |
| Snapshot undo / command objects | R. Nystrom, *Game Programming Patterns* (command chapter), gamedevpatterns.com — the editor's existing `UndoStack` design source |
| Volume by the divergence theorem over triangles (acceptance numbers) | Standard; as already used by `regia_asset_pipeline::closed_mesh` |
| UV planar/box projection | `regia_gen::uv` (ADR-7240), Regia's own — reused |

Behavior-only sources were read as public user documentation under ADR-1526/§ 2 rules; no proprietary engine
material, and no other engine is named in code, docs or UI.

## 18. Out of scope (recorded so lanes do not guess)

Boolean **union/subtract** of two arbitrary solids (the brush CSG of ADR-7809 stays the solid-composition
path); automatic UV unwrapping (seam+pack; would need its own algorithm provenance and an owner bar);
interactive UV editor; sculpting, brushes, subdivision surfaces, retopology; vertex bevel; edge dissolve,
vertex collapse, bridge tool, knife tool; multi-user modeling; persistent construction history (Q1); skinned
or morph-target editing (`model_skinned_refused`); import of non-glTF DCC formats beyond what the pipeline
already has.

## 19. Lanes

| Lane | Builds | Sections | After |
|---|---|---|---|
| `v08-pmodel-kernel` (8180) | `regia_gen::edit`: `EditMesh`, connectivity, all § 5 ops, `uv_project`, limits, errors, tests 1-2, provenance rows | § 4, § 5, § 7, § 13.1-13.2 | this spec merged (O-WAVE2 in, ADR-10625) |
| `v08-pmodel-document` (8181) | editor document resource, seeds (§ 5.9), snapshot undo, budget, autosave, dirty state, tests 13.3 | § 6, § 13.3 | `v08-pmodel-kernel` |
| `v08-pmodel-viewport` (8182) | Modeling mode, selection modes + picking, tools, gizmo path, overlays, keyboard, per-frame bounds, tests 13.4, 13.7 | § 8, § 9 | `v08-pmodel-document` |
| `v08-pmodel-agent` (8183) | the § 11 methods over the same ops, error codes, `book/agents/polygon-modeling.md`, COVERAGE row, agent suite, sample script | § 11, § 15, § 13.6 | `v08-pmodel-viewport` |
| `v08-pmodel-export` (8184) | export job, slots-to-primitives, `.meta` defaults, `replace_entity`, collider, round-trip test, perf rows, sample wiring | § 9, § 10, § 14, § 13.5 | `v08-pmodel-agent` |

Briefs staged as `queue/staged/v08/818[0-4]-<lane>.job`. Critical path is the chain itself: about 21-24 serial
work hours; 8182 and 8183 can overlap one lane each in calendar time if two model slots are free (8183 needs
8181 only for document calls, but its book screenshots use the viewport — keep the chain unless the lead
reorders). Each change: docs-only spec citations re-checked against its base before work starts.

## 20. Project questions (recommendations)

| # | Question | Recommendation |
|---|---|---|
| Q1 | Persist construction history (a new frozen modeling-document format in batch 3)? | No for v0.8: glTF round-trip covers blockout; revisit only if content teams actually re-open models to edit history |
| Q2 | Interior-edge extrude (creates non-manifold strips) in v0.8? | No: boundary-edge extrude covers blockout lips; interior extrude invites non-manifold documents the exporter would refuse |
| Q3 | True boolean union/subtract in the modeling tools? | No for v0.8: brush CSG (ADR-7809) plus plane cut and convex intersect cover the blockout cases; a solid boolean is its own spec |
| Q4 | Automatic UV unwrap? | Not in v0.8; projection UVs first, unwrap when a per-genre need is named (it needs a seam/pack algorithm and a quality bar) |
| Q5 | Default keymap for tools (E extrude, B bevel, Ctrl+R loop cut) | Follow the editor keymap file (`editor_keymap.ron`) with industry-standard letters; no fixed global shortcuts |

## 21. Catmull-Clark addition (ADR-15483)

Spec 152 adds the session subdivision modifier and supersedes this document's subdivision exclusion for that feature. The authored EditMesh and saved modeling-document shape remain unchanged. Uniform levels, semi-sharp edge and vertex assignments, boundary behavior, face-varying UV0, limit frames, the modeling toolbar and the `editor.model_subdivision`, `editor.model_crease` and `editor.model_subdivision_preview` contracts are defined in [152-subdivision-creases.md](152-subdivision-creases.md).
