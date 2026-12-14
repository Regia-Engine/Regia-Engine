# Terrain splines

A terrain spline is a spline whose control points carry a road **width** and **falloff** and that
flattens the terrain under it. Within half the width of the curve a height sample takes the
curve's height; across the falloff beyond each edge it blends back to the ground's own height
with a smoothstep; past the falloff the ground is untouched. Width and falloff interpolate between
control points, so a road can widen or narrow along its length.

The spline is the ordinary `Spline` component. Attaching declares two per-point `f32` attributes,
`terrain_width` and `terrain_falloff` (meters), so the level file format does not change: the
spline saves as any spline does, and the deformed heights save as terrain heights.

## editor.terrain_spline

```json
{"method":"editor.terrain_spline","params":{"op":"attach","entity":4294967296,"points":[[-40,12,0],[0,12,10],[40,12,0]],"width":6,"falloff":4}}
{"method":"editor.terrain_spline","params":{"op":"move_point","entity":4294967296,"index":1,"position":[0,12,25]}}
{"method":"editor.terrain_spline","params":{"op":"set","entity":4294967296,"index":2,"width":10}}
{"method":"editor.terrain_spline","params":{"op":"insert_point","entity":4294967296,"index":2,"position":[20,12,20]}}
{"method":"editor.terrain_spline","params":{"op":"remove_point","entity":4294967296,"index":2}}
{"method":"editor.terrain_spline","params":{"op":"paint","entity":4294967296,"layer":2,"strength":0.8}}
{"method":"editor.terrain_spline","params":{"op":"mesh","entity":4294967296,"prefab":"0123456789abcdef0123456789abcdef","spacing":12,"offset":5}}
{"method":"editor.terrain_spline","params":{"op":"split","entity":4294967296,"index":1}}
{"method":"editor.terrain_spline","params":{"op":"join","entity":4294967296,"other":4294967297}}
{"method":"editor.terrain_spline","params":{"op":"get","entity":4294967296}}
{"method":"editor.terrain_spline","params":{"op":"detach","entity":4294967296}}
```

Parameters:

- `op` (required): `attach`, `set`, `move_point`, `insert_point`, `remove_point`, `paint`, `mesh`,
  `split`, `join`, `detach` or `get`.
- `entity` (required): the spline entity id. `attach` adds a `Spline` when the entity has none.
- `terrain`: `attach` only; the terrain entity to deform. Default: the selected terrain, otherwise
  the first terrain.
- `points`: `attach` only; `[[x,y,z], ...]` control points in the entity's space, at least two.
  They replace the spline's points; without `points` the existing points are used.
- `width`: full road width in meters, 0 to 1000. `attach` sets every point (default 6); `set` and
  `insert_point` set the indexed point, or every point when `set` has no `index`.
- `falloff`: blend distance beyond each road edge in meters, 0 to 1000 (default 4).
- `index`: control point index. `insert_point` inserts before it (`index` equal to the point count
  appends); the new point copies its neighbor's width and falloff. `split` takes an inner point
  (1 to count - 2), which both halves keep.
- `position`: `[x,y,z]` for `move_point` and `insert_point`, in the entity's space.
- `coalesce`: `move_point` only. `true` joins this move to the previous coalescing move of the
  same point, so a drag is one undo step.
- `layer`: `paint` only; the terrain layer index painted under the road, or `-1` to stop painting
  (the painted weights go back to the ground's own).
- `strength`: `paint` only; the layer weight under the road's full width, 0 to 1 (default 1).
- `prefab`: `mesh` only; a prefab asset id (32 hex digits, dashes and a `guid:` prefix allowed)
  placed along the road, or `""` to remove the placed meshes.
- `spacing`: `mesh` only; meters between placed meshes along the curve, 0.5 to 1000 (default 10).
- `offset`: `mesh` only; sideways offset in meters, -1000 to 1000, positive to the right of the
  curve's direction (default 0).
- `other`: `join` only; the attached spline joined onto `entity` and then deleted.

Mutating ops return `{entity, terrain, changed, painted, rect, undoable}`: `changed` counts the
height samples rewritten, `painted` the layer weight samples rewritten, `rect` is the covered
`[column,row,width,height]` (or `null` when the spline is off the map). `split` returns
`{entity, new_entity, terrain, changed, painted, undoable}` and `join` returns
`{entity, removed, terrain, changed, painted, undoable}`. `get` returns `{entity, attached,
terrain, rect, points:[{position, width, falloff}], paint, mesh}`, where `paint` is
`{layer, strength}` or `null` and `mesh` is `{prefab, spacing, offset, instances}` or `null`
(`instances` counts the meshes placed now).

## Painting a layer

`paint` stores the layer and strength on the spline as two more attributes,
`terrain_paint_layer` and `terrain_paint_strength`. The layer's weight under the road follows the
same profile as the heights: the full strength within half the width, blending back to the
ground's own weight across the falloff. Like the heights, the editor keeps the weights the road
covered, so a moved point paints where the road now runs and gives back the weights where it left,
and a weight painted under the road by the brush is kept as an offset. The terrain needs a layer
weight map with that layer; a refused paint changes nothing.

## Placing meshes

`mesh` stores a prefab id, spacing and offset on the spline (`terrain_mesh`,
`terrain_mesh_spacing`, `terrain_mesh_offset`). The editor places one instance at the start of the
curve and then one every `spacing` meters, at most 1024 per spline, sitting on the terrain height
and turned so the prefab's +Z axis follows the curve. The instances are derived entities: they are
not saved, not on the undo stack, and are placed again whenever the spline, its transform or the
terrain under it changes. Undoing a `mesh` call removes them with the attributes.

## Split and join

`split` cuts an attached spline at an inner point: the entity keeps the points up to and including
that point, and a new entity (same parent, level and transform) takes the point and the rest,
attached to the same terrain with the same settings. `join` appends `other` to `entity` at their
nearest pair of end points, reversing `other` when its far end is the nearer one; ends within
1 cm weld into one point. Spline-wide settings (paint and meshes) come from `entity`, and
`other`'s entity is deleted. Both splines must be open, attached and on the same terrain, and the
joined spline may have at most 4096 points. Each is one undo entry with the entity spawn or delete.

## Undo and live updates

Each mutating call is **one undo entry** on the editor's history, holding the spline before and
after and the exact height samples it wrote; `editor.undo` and `editor.redo` restore both bit for
bit. A refused call changes nothing and adds no entry.

The editor remembers, for each attached spline, the heights it covered before it deformed them.
When a point moves, the samples the road leaves return to those heights and the samples it reaches
are flattened. When two attached splines overlap, moving or detaching one recomposes the remaining
spline over the bare base heights rather than resetting shared samples to bare ground. A sculpt made under the road by another tool is kept as an offset from the road's
heights. A spline changed another way (the entity moved by the gizmo, a generic spline edit, the
undo of either) re-deforms on the next editor frame; it adds no undo entry of its own, because
undoing the edit that moved the spline moves the heights back too. `detach` restores the covered
heights and layer weights and removes the spline's terrain attributes.

That memory lasts for the editor session. After a level is reopened, the deformed heights are
loaded as ordinary terrain; attach the spline again to keep editing it as a road, and its covered
heights then start from the loaded ground. The paint and mesh settings are saved on the spline;
the placed meshes come back once the spline is attached again.

## Terrain panel

The Terrain panel's **Terrain splines** section edits the selected spline: the point index, width,
falloff and an **Every point** switch, the paint layer and strength, the mesh prefab id, spacing
and offset, and the buttons **Attach as road**, **Apply width**, **Insert point** (halfway to the
next point), **Remove point**, **Apply paint**, **Apply meshes**, **Split at point**, **Join
selected** (with a second spline selected) and **Detach road**. Every field is a named, keyboard
reachable control, and each button makes the `editor.terrain_spline` call above. In the viewport,
the points of a selected spline drag on the ground plane and the road follows the drag; the drag
is one undo step.

## Limits and errors

A spline may cover at most 2^22 height samples (width plus falloff around the whole curve). The
road profile is evaluated at no more than 8192 points along the curve, no farther apart than half
a sample or a quarter of the widest reach. Every refused call returns `terrain_spline_invalid`
with a message naming the parameter or state: an unknown op, a missing or dead entity, a missing
terrain, fewer than two points, removing below two points, an index out of range, a value of the
wrong type, attaching an attached spline, editing a spline that is not attached, a spline whose
declared attributes clash with the terrain attributes, an active terrain stroke, a paint layer the
terrain has no weights for, a prefab that is not an asset id, a split at an end point, a join of a
spline with itself, of a closed or detached spline or across two terrains, or a join past 4096
points. A `width` or
`falloff` outside 0 to 1000, a `layer` outside -1 to 65535, a `strength` outside 0 to 1, a
`spacing` outside 0.5 to 1000, an `offset` outside -1000 to 1000, a `prefab` over 64 bytes, more
than 4096 `points` or more than three `position` values is refused with `F0002` by the method's
parameter contract before the method runs. These methods
require scene-edit permission.

Verification: `terrain_spline` unit tests cover the profile weight, flattening and blending,
restore-on-move, coalesced drags, foreign sculpts under the road, live re-deform after a direct
spline or transform change, exact undo/redo, refused edits, layer painting that follows a moved
point, mesh placement along the curve, and a viewport point drag as one undo step. The
`terrain_splines` integration tests drive the real dispatcher: attach, move a point, a refused
call and undo/redo, and split and join with undo and redo.
