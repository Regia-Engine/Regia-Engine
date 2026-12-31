# Brush strokes on meshes

`agent.guide { "topic": "mesh-brush" }` describes surface snapping and cloth painting. Both tools record one document
edit per completed stroke on the editor undo stack. A stroke that produces no change leaves the stack untouched.

## `editor.surface_snap_stroke`

The method accepts 1–4,096 ordered pane-local pixel `points` as `[x, y]` pairs. Set `view`, `width` and `height`
to match the pane (defaults are `perspective`, 640 and 480). Specify the moving `entity` or use the primary selection.
The picker excludes the moving entity and its descendants. At each point it uses the nearest drawn mesh or terrain
hit. Set `align` to turn the entity's up axis toward the normal and `offset` to lift its pivot along the normal in
meters. Set `rest` to keep the height and the turn that the entity has against the surface below it, in place of `align`.
The three options default to the viewport's surface-snap settings.

Each `hits` entry gives `entity`, `position` and `normal` in world space, or `null` for a miss. The last hit sets
the pivot position. `applied` reports whether the pose changed. The method requires `edit_scene` permission.

```json,ignore
{"method":"editor.surface_snap_stroke","params":{"points":[[280,240],[320,240],[360,240]],"view":"front","width":640,"height":480,"align":true,"offset":0.1}}
```

Read `editor.history` before and after to check that the undo depth rose by one. Call `editor.undo` to restore the
original transform and `editor.redo` to replay the applied pose.

| Error code | Cause |
|---|---|
| `surface_snap_no_entity` | The request has no entity and the selection is empty. |
| `surface_snap_no_transform` | The moving entity has no transform. |
| `surface_snap_bad_parent` | The parent transform does not yield a finite local pose. |
| `invalid_params` | The request has missing or malformed points, options or pane values. |

## `editor.cloth_paint_stroke`

Supply exactly one of `points` (rest-mesh model-space triples) or `pixels` (pane-local pairs). The `pixels` form
uses `view`, `width` and `height` and raycasts the target's simulation rest mesh. A missed pixel breaks the segment.
Provide `pressures` with one finite `0..=1` value per point or pixel. Omitting it gives every sample full pressure.
The brush interpolates pressure between adjacent hits and multiplies `strength` by the pressure at each dab.
`radius` sets the rest-mesh footprint, `falloff` is `linear`, `smooth` or `hard`, and `spacing` is the maximum
distance between dabs on each segment. Its default is one quarter of the radius. Use zero to dab at the supplied
hits. See [Cloth and ropes](cloth.md) for `path`, `entity`, `map`, `value` and `values`.

```json,ignore
{"method":"editor.cloth_paint_stroke","params":{"points":[[0,-0.1,0],[0.2,-0.1,0]],"pressures":[0,1],"map":"reach","value":0,"radius":0.05,"spacing":0.025,"falloff":"smooth","strength":1,"values":true}}
```

The result includes model-space `dabs`, `changed` vertex count, `instances` updated, and `undo_depth`. Invalid
point shapes and pressure arrays give `invalid_params`. More than 16,384 expanded dabs gives `cloth_panel_bad_value`.

A viewport drag starts a background job of kind `cloth_paint` on release. `editor.cloth_panel_state` reports its ID
in `paint_job`.
Poll `agent.job_status` for progress and completion, or call `agent.job_cancel` with the job ID to discard it.
A failed job reports `cloth_panel_paint_worker_failed` if the worker stops, `cloth_panel_paint_stale` if the cloth
changed during preparation, or the cloth edit's error code. A worker that could not start reports
`cloth_panel_paint_worker_failed` on the panel, and `job_start_failed` in the job registry.

## Rust integration

Build a `mesh_brush::BrushRay` from a pane pixel. `pick_drawn` returns the hit triangle, barycentric coordinates,
normal and mesh owner. `pick_indexed` takes a custom mesh and returns a model-space hit. Use `pick_path` to walk a
pane path in order and keep track of misses. Feed hit positions and
pressures to `Stroke`, call `break_segment` on misses, and sample dabs with a `Brush`. `Dab::weight` evaluates a
dab's pressure-scaled falloff. If you need every intermediate dab on a face, project each interpolated center
back onto the target. Submit the resulting document command with `commit_stroke`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.surface_snap_stroke {"points": []}
```
