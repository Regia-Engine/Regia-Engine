# Vertex painting on placed meshes

`agent.guide { "topic": "mesh-paint" }` summarizes the methods on this page. Vertex painting writes colors or
blend weights onto the vertices of a placed mesh. The paint belongs to the placed entity, not the mesh asset: two
placements of one mesh can carry different paint, and the shared mesh is never changed. Each stroke that changes
the paint is one step on the global undo stack; a stroke that changes nothing adds no step.

The paint is stored in the entity's `MeshPaint` component, which saves with the level. It holds one layer per drawn
part of the model, in part order, with one packed linear RGBA8 color per vertex. When a mesh is re-imported with a
different vertex count, the layer for that part becomes *stale*: the part draws its own colors again and
`editor.mesh_paint_state` reports `stale: true`. Paint a stale part again, or clear the paint, to replace the layer.

Painted parts draw a per-instance copy of their mesh. The extra memory is the saved paint plus those copies.
Every method reports it as `memory`: `paint_bytes` (saved colors), `mesh_bytes` (painted copies) and
`total_bytes`.

## `editor.mesh_paint_stroke`

Supply exactly one of `pixels` or `points`:

- `pixels`: 1–4,096 ordered pane-local `[x, y]` pairs. Set `view`, `width` and `height` to match the pane (defaults
  are `perspective`, 640 and 480). Each pixel is picked onto the target mesh. Front faces only, unless
  `backfaces` is true. A missed pixel breaks the stroke into segments and counts in `misses`.
- `points`: 1–4,096 world-space brush centers `[x, y, z]`. Add `direction` (the view direction) to skip vertices
  facing away from it; without it, every vertex in reach is painted.

Specify the `entity` (the placed mesh or one of its parts) or use the primary selection. The entity must draw a
mesh: a mesh source, a greybox primitive, or a mesh renderer.

| Parameter | Meaning |
|---|---|
| `mode` | `color` (default) paints `color`. `erase` moves vertices back toward `erase_color`, or the mesh's own vertex colors when `erase_color` is not given. `weight` paints a blend weight. |
| `color`, `erase_color` | `[r, g, b]` or `[r, g, b, a]`, linear `0..=1`. `color` defaults to white. |
| `swap` | Exchanges the paint and erase colors for this stroke. |
| `channels` | Some of `"rgba"`: the channels a color or erase stroke writes (default all four). |
| `layer`, `layers` | Weight mode: paint channel `layer` and keep the first `layers` channels (2–4, default 4) summing to one. |
| `radius` | Brush radius in meters (default 0.25). |
| `falloff` | `linear`, `smooth` (default) or `hard`. |
| `spacing` | Distance between dabs along each segment in meters. Default a quarter of the radius; 0 dabs only at the supplied positions. |
| `strength` | How far one stroke moves a fully covered vertex toward its target, `0..=1` (default 1). |
| `flow` | How quickly coverage builds with each dab, `0..=1` (default 1). |
| `pressures` | One `0..=1` pen pressure per pixel or point (default 1). Pressure scales each dab. |
| `backfaces` | Also paint faces turned away from the view (default false). |

Coverage builds up within one stroke (overlapping dabs add toward full coverage). It never overshoots, so dragging
back and forth over a spot inside one stroke does not paint past `strength`.

```json,ignore
{"method":"editor.mesh_paint_stroke","params":{"pixels":[[300,240],[340,240]],"view":"front","width":640,"height":480,"color":[1,0,0],"channels":"r","radius":0.5,"falloff":"smooth","strength":1,"flow":0.5}}
```

The result has `entity`, `hits` (stroke positions that landed), `misses`, `dabs`, `changed`, `undo_depth` and
`memory`.

```json,ignore
{"entity":4294967300,"hits":2,"misses":0,"dabs":3,"changed":true,"undo_depth":1,"memory":{"paint_bytes":96,"mesh_bytes":1248,"total_bytes":1344}}
```

Weight mode writes channel `layer` toward one and scales the other weight channels so the first `layers` channels
still sum to one. A `mode: "erase"` stroke moves weight channels back toward the mesh's own vertex colors.

## `editor.mesh_paint_state`

Reads the paint without changing it. Each `parts` entry reports `part` (index), `entity` (the part entity),
`vertex_count`, `painted`, `stale`, `paint_bytes` and `colors`. `colors` holds the drawn linear color at each index
in `vertices` (up to 256), or `null` past the end of the mesh. `has_paint` is true when the entity has a
`MeshPaint`.

```json,ignore
{"method":"editor.mesh_paint_state","params":{"vertices":[0,1,2]}}
```

## `editor.mesh_paint_clear`

Removes the entity's paint in one undo step, so every part draws the mesh's own colors again. The result has
`entity`, `cleared` and `memory`.

```json,ignore
{"method":"editor.mesh_paint_clear","params":{}}
```

## Errors

| Error code | Cause |
|---|---|
| `mesh_paint_no_entity` | The request has no `entity` and the selection is empty. |
| `mesh_paint_no_mesh` | The entity draws no mesh. |
| `mesh_paint_bad_settings` | An unknown `mode` or `falloff`, bad `channels`, a weight `layer`/`layers` out of range, a `radius` outside `(0, 1000]` meters, or `strength`/`flow` outside `0..=1`. |
| `mesh_paint_bad_stroke` | Both or neither of `pixels` and `points`, malformed positions, a pressure outside `0..=1`, or a stroke the brush refuses (bad spacing, too many dabs). |
| `mesh_paint_none` | `editor.mesh_paint_clear` on an entity with no paint. |
| `not_found` | `entity` names an entity that does not exist. |
| `invalid_params` | A malformed color, `direction`, `vertices` list or pane value. |

## Rust integration

`regia_render::MeshPaint` is a reflected component; `regia_render::mesh_paint::apply_paint` returns a painted copy
of a `CpuMesh` for one layer. In the editor, `regia_editor::mesh_paint::paint_stroke` computes the paint a stroke
produces from brush dabs (`mesh_brush::Stroke::dabs`), and `MeshPaintCommand` applies it as one undoable command.
`sync_mesh_paint` swaps painted copies into the part renderers; `resolve_mesh_sources` calls it, so paint follows a
mesh re-resolve.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.mesh_paint_clear
editor.mesh_paint_state
editor.mesh_paint_stroke
```
