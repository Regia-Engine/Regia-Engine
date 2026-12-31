# Vertex painting on placed meshes

`agent.guide { "topic": "mesh-paint" }` summarizes the methods on this page. Vertex painting writes colors or
blend weights onto the vertices of a placed mesh. The paint belongs to the placed entity, not the mesh asset: two
placements of one mesh can carry different paint, and strokes never change the shared mesh. Each stroke that changes
the paint is one step on the global undo stack; a stroke that changes nothing adds no step.

Two more methods write to the source files instead: `editor.mesh_paint_bake_source` moves a placement's vertex paint
into its glTF model, and `editor.mesh_paint_texture` paints the base color image a mesh is drawn with. Use a vertex
stroke for paint that differs per placement, and the other two for paint every placement should show.

The paint is stored in the entity's `MeshPaint` component, which saves with the level or prefab
([format `mesh-paint` v1](../../docs/formats/mesh-paint-v1.md)). It holds one layer per drawn part of the model, in
part order: one packed linear RGBA8 color per vertex, and where that vertex was (position and normal).

## Paint in games

A game with `RenderPlugin` draws the paint: `sync_runtime_mesh_paint` gives each painted instance its own copy of
the mesh before the frame is extracted and puts the shared mesh back when the paint is removed. No call is needed. A cook turns a
model to face -Z, reorders vertices and splits merged parts. Paint is matched by position, so the cooked model shows
what the editor showed. A game that loads models without the cook's turn inserts
`regia_render::mesh_paint::PaintFrame::Source`.

## When the source model changes

The same matching applies when a source file is exported again. Each vertex takes the color of the painted vertex at
its position with the closest normal; new geometry takes a blend of the nearest painted vertices. Replacing the file
with an earlier version brings the earlier paint back, because the component itself is not rewritten.

A layer that matches no part is *stale*: the part draws its own colors, `editor.mesh_paint_state` reports
`stale: true`, and the layer stays saved in case the mesh comes back. Paint the part again, or clear the paint, to
replace it. Paint saved before the format had a version matches by vertex count until its mesh is next resolved in
the editor; save the level then, and the positions are stored.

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

## `editor.mesh_paint_bake_source`

Moves a placement's paint into the vertex colors (`COLOR_0`) of the `.gltf` or `.glb` it draws and removes its
`MeshPaint`. Every placement of the model and the cooked model then have the paint; a placement with its own
`MeshPaint` keeps drawing that. The rest of the file keeps its content (JSON keys may change order). The new file is
loaded and compared with the drawn paint before it replaces the source.

```json,ignore
{"method":"editor.mesh_paint_bake_source","params":{"entity":4294967300}}
```

The result has `entity`, `path` (relative to the project), `vertices` (how many vertices were written; 0 when the
file already had these colors), `primitives` (glTF primitives written), `bytes` (the new file size) and
`undo_depth`. The file and the component change in one undo step. Undo and redo
refuse and change nothing when the file on disk was changed by something else in between.

## `editor.mesh_paint_texture`

Paints one brush stroke into the base color image a placed mesh is drawn with. It takes the same stroke parameters
as `editor.mesh_paint_stroke`, except `layer` and `layers`, with these differences:

- `mode` is `color` or `erase`. `erase` needs `erase_color`: an image does not keep what was under the paint.
- `channels` defaults to `rgb`, so a stroke leaves alpha alone.

The image is the `base_color_map` of the `.material.ron` the placement uses, or the base color texture of the glTF
material. It must be an 8-bit `.png` file, or an 8-bit PNG or JPEG stored inside the `.gltf`/`.glb` (written back as
PNG). Each texel takes the brush weight at its world position, so the stroke keeps its size on stretched texture
coordinates. Two texels past a texture seam are painted too, unless another triangle uses them. Texels the stroke
does not reach, and channels it does not write, keep their exact values. The image keeps its size.

```json,ignore
{"method":"editor.mesh_paint_texture","params":{"points":[[0.25,0.25,0]],"direction":[0,0,-1],"color":[1,0,0],"radius":0.2,"falloff":"hard"}}
```

```json,ignore
{"entity":4294967300,"hits":1,"misses":0,"dabs":1,"changed":true,"textures":[{"path":"assets/models/panel.png","image":null,"texels":129,"width":32,"height":32}],"skipped":[],"undo_depth":1}
```

`textures` lists each changed image; `image` is the glTF image index for an image inside a model file, otherwise
`null`. `skipped` lists the parts under the stroke that have no image to paint, with the `reason`. One stroke is one
undo step, with the same check as above before a file is overwritten.

Everything that uses the image shows the stroke: other placements, other materials, and other places on the same
mesh when its texture coordinates overlap or repeat. The material's base color factor and the vertex colors multiply
the image, so the drawn color can differ from `color`. Color profile data in the PNG is not kept.

## Errors

| Error code | Cause |
|---|---|
| `mesh_paint_no_entity` | The request has no `entity` and the selection is empty. |
| `mesh_paint_no_mesh` | The entity draws no mesh. |
| `mesh_paint_bad_settings` | An unknown `mode` or `falloff`, bad `channels`, a weight `layer`/`layers` out of range, a `radius` outside `(0, 1000]` meters, or `strength`/`flow` outside `0..=1`. |
| `mesh_paint_bad_stroke` | Both or neither of `pixels` and `points`, malformed positions, a pressure outside `0..=1`, or a stroke the brush refuses (bad spacing, too many dabs). |
| `mesh_paint_none` | `editor.mesh_paint_clear` on an entity with no paint. |
| `mesh_paint_newer_version` | The `MeshPaint` was saved by a newer engine. It is not changed. |
| `mesh_paint_no_paint` | `editor.mesh_paint_bake_source` on an entity with no paint. |
| `mesh_paint_source_not_gltf` | The placement does not draw a `.gltf` or `.glb`. |
| `mesh_paint_source_unsupported` | The model file cannot take the colors, for example a Draco-compressed primitive. |
| `mesh_paint_stale` | A layer matches no part of the model. Paint the part again or clear the paint first. |
| `mesh_paint_shared_primitive` | Two parts draw one glTF primitive with different paint, so the file cannot hold both. |
| `mesh_paint_no_texture` | No part under the stroke has a base color image to paint. |
| `mesh_paint_texture_unsupported` | The image is not an 8-bit PNG (or embedded JPEG), is larger than 8192 texels a side, or the stroke covers too many texels. |
| `mesh_paint_write_failed` | A file could not be written, or changed on disk. Nothing was changed. |
| `path_outside_project` | The file to write is outside the project. |
| `not_found` | `entity` names an entity that does not exist. |
| `invalid_params` | A malformed color, `direction`, `vertices` list or pane value. |

## Rust integration

`regia_render::MeshPaint` is a reflected component; build one with `MeshPaint::new`.
`regia_render::mesh_paint::resolve_paint` finds the layer and vertex colors for each mesh, and
`sync_mesh_paint_with` draws them; `RenderPlugin` runs it for games and `resolve_mesh_sources` for the editor. In the
editor, `regia_editor::mesh_paint::paint_stroke` computes the paint a stroke produces from brush dabs
(`mesh_brush::Stroke::dabs`), and `MeshPaintCommand` applies it as one undoable command.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.mesh_paint_bake_source
editor.mesh_paint_clear
editor.mesh_paint_state
editor.mesh_paint_stroke
editor.mesh_paint_texture
```
