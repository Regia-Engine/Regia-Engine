# Collision from mesh

`editor.mesh_collision` fits colliders to the geometry of mesh entities (ADR-13310). It shows the result in the
viewport as a preview first, then writes it as `Collider` components in one undo step. In the editor the same
steps are in the Outliner's context menu: **Collision from mesh…** opens a window with the fit, its settings, and
**Preview**, **Apply** and **Cancel**.

## Fits

| `fit` | Collider | How it is fitted |
|---|---|---|
| `box` (default) | `Box` | The mesh's axis-aligned bounds; the collider offset is the bounds' center. |
| `sphere` | `Sphere` | Centered on the bounds' center, the radius reaching the farthest vertex. |
| `capsule` | `Capsule` | Along the bounds' longest axis (ties go to Y, then X); the radius is the farthest vertex from that axis, and the half height is the shortest that still holds every vertex inside the end caps. |
| `hull` | `ConvexHull` | One convex hull of the vertices, at most `max_hull_vertices` points. |
| `convex_split` | `Compound` of hulls (or one `ConvexHull`) | The mesh is split into at most `max_hulls` convex parts with the engine's convex decomposition (`resolution`, `max_concavity`, `max_hull_vertices`). |

Fits are made in the mesh's model space. The physics bodies take an entity's translation and rotation but not its
scale, as for runtime mesh colliders, so a scaled entity's collider is the unscaled mesh's fit. Extents and radii
are at least 1 mm.

The mesh comes from the entity's loaded model, its `MeshSource` (a project mesh or `builtin:cube`,
`builtin:sphere`, `builtin:plane`), its primitive, or its own `MeshRenderer`, in that order.

## Targets

- `entities`: entity ids.
- `asset`: a mesh path. Every entity whose `MeshSource` uses it is a target. Not together with `entities`
  (`mesh_collision_bad_params`).
- Neither: the selection.

A preview is all or nothing: if one target has no mesh, nothing is previewed.

## Method

| Method | Params | Result |
|---|---|---|
| `editor.mesh_collision` | `action?` (`state` default, `preview`, `apply`, `cancel`), `fit?`, `entities?`, `asset?`, `max_hulls?` (1-64, default 16), `resolution?` (8-256, default 64), `max_concavity?` (0-1, default 0.01), `max_hull_vertices?` (0 = no limit, or 4-4096, default 64) | `ok`, `preview` (a preview is shown), `fit`, `params` (`max_hulls`, `resolution`, `max_concavity`, `max_hull_vertices`), `entries` (one per target: `entity`, `shape`, `offset` (`[x, y, z]` translation of the collider in the entity), `hulls`), and after `apply` `applied` (the number of entities written) |

`shape` has a `kind` (`box`, `sphere`, `capsule`, `convex_hull`, `compound`, `other`) and the fields of that kind:
`half_extents` (box), `radius` (sphere and capsule), `half_height` and `axis` (`x`, `y` or `z`, capsule), `points`
(the hull's point count) and `parts` (the compound's part count).

- `preview` fits and shows, and writes nothing. The preview is view state, off the undo stack.
- `apply` writes the preview. With `fit`, `entities` or `asset` it previews those first. An entity that already
  has a `Collider` keeps its material, layer, sensor flag and events: only the shape and the offset change. The
  whole apply is one undo step; undo puts back each entity's earlier collider, or removes the new one.
- `cancel` drops the preview.
- `state` reads the current preview.

```json
{ "action": "preview", "fit": "box", "entities": [4294967301] }
→ { "ok": true, "preview": true, "fit": "box",
    "params": { "max_hulls": 16, "resolution": 64, "max_concavity": 0.01, "max_hull_vertices": 64 },
    "entries": [ { "entity": 4294967301, "shape": { "kind": "box", "half_extents": [0.5, 0.5, 0.5] },
                   "offset": [0, 0, 0], "hulls": 1 } ] }
{ "action": "apply" }
→ { "ok": true, "preview": false, "fit": "box", "params": { … }, "entries": [], "applied": 1 }
```

`convex_split` runs in the call. Its time grows with `resolution` and `max_hulls`; keep them low for large meshes.

## Showing collision for the selection only

The viewport's collider overlay (`editor.set_viewport { colliders }`) has a selected-only mode,
`colliders_selected`: see [viewport show flags](viewport-flags.md). The mesh-collision preview is drawn whether or
not the overlay is on.

## Errors

Refusals are `invalid_params` (`F0002`) with `data.reason`:

| Reason | Meaning |
|---|---|
| `mesh_collision_no_target` | No `entities`, no instance of `asset` and nothing selected; or an id that is not an entity. |
| `mesh_collision_no_mesh` | A target has no mesh geometry. |
| `mesh_collision_unknown_fit` | `fit` is not `box`, `sphere`, `capsule`, `hull` or `convex_split`. |
| `mesh_collision_bad_params` | An unknown `action`, both `entities` and `asset`, an `asset` that is not a string, or a split setting out of range or of the wrong type. |
| `mesh_collision_degenerate_mesh` | The mesh has no usable vertices or triangles for the fit, its vertices lie on one plane (`hull`), or the split made no hulls. |
| `mesh_collision_decompose_failed` | The convex decomposition refused the mesh; the message names its own code. |
| `mesh_collision_no_preview` | `apply` with nothing previewed and no targets given. |

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.mesh_collision
```
