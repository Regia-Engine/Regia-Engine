# Instance brush (place mesh instances on any surface)

The instance brush places individual mesh instances on whatever the viewport draws: terrain,
static meshes, or both in one stroke (ADR-13593). Each instance is an ordinary level entity, a root
with a `Transform` and a `MeshSource` naming the mesh, so you can select it, move it, delete it and
save it like any other entity. Instances land in the current level and layer.

The instance brush works next to [painted scatter](terrain-scatter-paint.md) and does not replace
it. Painted scatter stores density per terrain tile and draws it through the scatter field. The
instance brush makes real entities and works on any surface.

## Palette

The palette is editor tool state, not part of the level. It holds the entries, the brush radius
and the seed of the next stroke.

```json
{ "method": "editor.instance_palette",
  "params": { "op": "add", "mesh": "assets/props/rock_a.glb", "density": 0.4,
              "scale_min": 0.8, "scale_max": 1.5, "slope_max": 35.0, "radius": 3.0 } }
```

```json
{ "entries": [ { "mesh": "assets/props/rock_a.glb", "enabled": true, "density": 0.4,
                 "scale_min": 0.8, "scale_max": 1.5, "yaw_min": 0.0, "yaw_max": 360.0,
                 "align_to_normal": true, "slope_min": 0.0, "slope_max": 35.0,
                 "height_min": -100000.0, "height_max": 100000.0 } ],
  "radius": 3.0, "seed": 0 }
```

| Parameter | Meaning | Default |
|---|---|---|
| `op` | `get`, `add`, `set`, `remove` or `clear` | `get` |
| `index` | The entry `set` and `remove` change | |
| `mesh` | A glTF/GLB path under `assets/` or a built-in (`builtin:cube`); required for `add` | |
| `enabled` | A disabled entry places nothing, and erase, select and reapply leave its instances alone | true |
| `density` | Instances per square meter for paint and fill, 0 to 100 | 0.5 |
| `scale_min`, `scale_max` | Uniform scale range | 1, 1 |
| `yaw_min`, `yaw_max` | Rotation about the instance's up, degrees | 0, 360 |
| `align_to_normal` | Turn the instance's up onto the surface normal; otherwise world up | true |
| `slope_min`, `slope_max` | Surface slope range, degrees from world up, 0 to 180 | 0, 90 |
| `height_min`, `height_max` | World height range of the placement point, meters | ±100000 |
| `radius` | Brush radius, meters, above 0 and at most 1000 (any op) | 2 |
| `seed` | Seed of the next stroke (any op) | 0 |

A palette holds at most 64 entries. A call is checked as a whole before anything changes, so a
refused call leaves the palette as it was. Every op returns the palette.

An instance belongs to an entry when it is a root entity whose `MeshSource` mesh is the entry's
mesh. When two entries share a mesh, the first enabled one owns its instances.

**Scale and yaw come from the instance's guid.** Each instance draws its scale and yaw from a hash
of its `EntityGuid`, which is saved with the level. After you change an entry's ranges, `reapply`
moves every instance to the same relative place in the new range, so the same level and palette
always give the same transforms.

## Strokes

```json
{ "method": "editor.instance_brush",
  "params": { "mode": "paint", "points": [[320, 240], [360, 250], [400, 262]], "view": "perspective" } }
```

```json
{ "mode": "paint", "entities": [4294967310, 4294967311, 4294967312], "count": 3,
  "filtered": 1, "missed": 0, "truncated": false, "undoable": true }
```

| Parameter | Meaning | Default |
|---|---|---|
| `mode` | `paint`, `place`, `erase`, `select`, `reapply` or `fill` (required) | |
| `points` | Ordered pane pixels `[[x, y], ...]`, at most 4096 | |
| `radius` | Brush radius for this stroke only, meters | the palette's |
| `entry` | The entry `place` uses | the first enabled one |
| `entity` | The mesh entity `fill` covers | the primary selection |
| `seed` | Seed of the candidate positions | the palette's seed, which then advances |
| `width`, `height`, `view` | The pane the pixels are in: size in pixels and camera (`perspective`, `top`, `front`, `side`) | 640, 480, `perspective` |

| Result key | Meaning |
|---|---|
| `mode` | The mode that ran |
| `entities` | The instances created, erased, selected or re-tuned. For erase these are the ids the instances had before the stroke |
| `count` | How many entities that is |
| `filtered` | Candidates the slope or height filter dropped |
| `missed` | Stroke points or candidates whose ray met no surface |
| `truncated` | The stroke reached 4096 instances and stopped placing |
| `undoable` | The stroke pushed one undo step. It is false when the stroke changed nothing, and always false for `select` |

The brush's rays pass through the palette's own instances, so new instances sit on the surface
under them, never on top of other instances.

- **paint** walks the stroke in dabs one radius apart. At each dab, for each enabled entry, it fills
  the disc up to `density × π × radius²` instances, counting the instances already there.
  **Density is a target, not an amount**: painting the same place again adds nothing. A target
  below one instance places one with that probability, so a low density still fills in over many
  dabs. Candidates are spread evenly over the disc in the surface's tangent plane and dropped onto
  the surface along its normal, so the brush works on walls and slopes as well as on flat ground.
- **place** puts one instance of one entry at each stroke point.
- **erase** removes the instances of enabled entries inside each dab's disc.
- **select** selects the instances of enabled entries inside each dab's disc. Selection is not an
  undo step.
- **reapply** recomputes scale, yaw and normal alignment from the current entry settings, for the
  instances inside the stroke or, with no `points`, for the selected instances. Positions stay. An
  instance whose transform does not change is left out of the undo step.
- **fill** covers a mesh entity's surface with `density × area` instances per enabled entry,
  sampled evenly over its triangles in their current world pose. A skinned mesh is sampled in its
  bind pose.

Every candidate must pass its entry's slope and height filters. The slope is measured from the
surface normal on the side facing the camera (for fill, from the triangle's face normal).

**One stroke is one undo step.** `editor.undo` removes everything a paint, place or fill created,
restores everything an erase removed, and puts back every transform a reapply changed.

## Check it

1. `editor.instance_palette { op: "add", mesh: ... }`, then `editor.instance_brush { mode: "paint", points }`.
2. `editor.outliner_rows` lists the instances by mesh name; `seeing.screenshot` shows them.
3. `editor.undo` once: `count` instances fewer.

## Errors

Every refusal leaves the level, the palette and the undo stack unchanged. `data.reason` is one of:

| Reason | Code | Meaning |
|---|---|---|
| `instance_brush_bad_mode` | F0002 | `mode` is missing or not one of the six |
| `instance_brush_bad_points` | F0002 | `points` is not an array of `[x, y]` pixels, is empty, or has more than 4096 points |
| `instance_brush_bad_radius` | F0002 | `radius` is not above 0 and at most 1000 |
| `instance_brush_bad_seed` | F0002 | `seed` is not a non-negative integer |
| `instance_brush_bad_entry` | F0002 | `entry` is not a non-negative integer |
| `instance_brush_no_points` | F0003 | paint, place, erase or select got no points |
| `instance_brush_empty_palette` | F0003 | paint, place or fill with no enabled entry |
| `instance_brush_unknown_entry` | F0003 | `entry` names no palette entry |
| `instance_brush_disabled_entry` | F0003 | `entry` names a disabled entry |
| `instance_brush_no_target` | F0003 | fill without `entity` and with nothing selected |
| `instance_brush_no_mesh` | F0003 | the fill target draws no triangles |
| `instance_palette_bad_op` | F0002 | `op` is not get, add, set, remove or clear |
| `instance_palette_bad_field` | F0002 | a field has the wrong type, is out of range, or a min is above its max; `add` without `mesh` |
| `instance_palette_bad_index` | F0002 | `index` is missing or not a non-negative integer |
| `instance_palette_unknown_entry` | F0003 | `index` names no entry |
| `instance_palette_full` | F0002 | `add` on a palette with 64 entries |

A `fill` whose `entity` is not a live entity is refused with the editor's usual unknown-entity error.

## Not yet

The palette panel, painting with the mouse in the viewport, dragging meshes in from the content
browser, prefab entries and colliders on instances come in a later release.
