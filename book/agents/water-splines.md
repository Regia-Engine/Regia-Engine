# Water splines

A water spline is a spline that builds a water body and, optionally, carves the terrain under it.
There are three kinds:

- **River**: an open spline. Each control point carries a **width** (bank to bank), a **depth**
  (at the centerline) and a surface **speed**; the water flows in point order. The spline becomes a
  ribbon water body resampled every 0.5 m or less.
- **Lake**: a closed spline. The water surface sits at the first point's height, the outline is
  the curve, and the **depth** is one value for the whole lake.
- **Ocean edge**: an open spline that is a shoreline. Water fills the side to the right of the
  point order (looking from the first point to the last) and reaches 2 km out; the other side is
  land.

The spline is the ordinary `Spline` component with per-point `f32` attributes `water_width`,
`water_depth` and `water_speed` and the name attributes `water_kind` and `water_carve_blend`, plus
the carve band attributes `water_carve_falloff` and `water_carve_edge`. The water body is the
ordinary `WaterBody` component, rebuilt whenever the spline changes. The spline and the body save
with the level, and a reload does not rebuild a body that already matches its spline. What the
carves took from the terrain is saved beside it (see [Carving](#carving)).

## Create menu

**Create ▸ River**, **Create ▸ Lake** and **Create ▸ Ocean edge** (also the command palette and
`editor.create_entity` kinds `river`, `lake` and `ocean_edge`) place a water spline with defaults
at the given position in one undo step:

| Kind | Points | Size | Width | Depth | Speed |
| --- | --- | --- | --- | --- | --- |
| `river` | 3 | 20 m long, along +X | 4 m | 1.5 m | 1 m/s |
| `lake` | 4 | 10 m radius | | 2 m | |
| `ocean_edge` | 2 | 20 m shore, water toward +Z | | 5 m | |

Water planes and fog volumes are Create entries too (`water_plane`, `fog_volume`).

## Viewport handles

Select a water spline to see its handles. A river has, at each point, a **width** handle on each
bank, a **depth** handle under the centerline and a **flow** arrow downstream. Lakes and ocean
edges have a depth handle at each point.

- Dragging a width handle moves that bank and keeps the far bank where it is (the point moves to
  the new middle). Hold **Alt** to widen both banks about the centerline.
- Dragging the depth handle sets the depth to the distance below the point.
- Dragging the flow arrow sets the speed to half the arrow's length.

Each drag is one undo step. During a drag the water body follows the handle; the terrain carve
waits for the release.

## Carving

A carve lowers the terrain to the water's bed: the bed is a bowl across a river's width and a
shelf inside a lake's shore, and it fades back to the ground across the **falloff** band (default
3 m) beyond the water's edge. The **edge** (default 0.1 m) is a lip kept above the bed at the
water's edge. Blends:

- `lower` (the river and lake default): a sample only ever goes down. Stacked lower carves never
  raise one another's bed.
- `set`: the sample takes the bed height.
- `raise`: a sample only ever goes up.
- `off` (the ocean edge default): no carve.

A carve owns only the samples it changed. Editing the spline gives them back first and carves
again; deleting the spline (or undoing its creation) gives them back bit for bit. A sample
sculpted after the carve keeps the sculpt. Where waters overlap, deleting one gives back only its
own share: a lower carve hands its ground to the carve above it, which blends again from there.
Undo and redo put back the exact earlier heights.

**Carves are saved.** A level save writes `<map>.terrain.watercarves` beside the terrain
(`docs/formats/terrain-watercarves.md`, ADR-16677): the ground below every carve, each carve named by
its water's stable scene id. After a reload the water still owns its carve, so deleting it gives the
ground back, keeps later sculpts and can be undone, as in the session that made it. Saved terrain
heights have 16 bits, so ground given back after a reload is exact to that step (the map's height
scale divided by 65535). Notes:

- A level saved before the file existed has no record of the ground below its waters. The first open
  takes the saved ground as it is and carves once more; the ground from before that is not known.
- A file that is damaged, or written by a newer engine, is never overwritten. Its waters report
  `carve.state` `refused` with `water_carve_file_invalid` or `water_carve_file_version`, and nothing
  is carved or given back on that terrain. Restore the file, or delete it to carve from the ground
  as it is, and open the level again.
- The carve of a water that is not in the open level (its entity was removed outside the editor)
  stays in the file and in the ground.
- A terrain edit layer above a carve changes what the samples hold, so they count as sculpted and
  stay when the water goes.
- Only the terrain a level saves keeps its carves. Commit the file with the level.

A carve is refused, with the water still built, when:

- the project's terrain-edit policy is off (`water_carve_not_allowed`; `[procgen] terrain_edits`);
- it would cover more than 1024 × 1024 samples (`water_carve_too_large`);
- a `set` or `raise` carve overlaps samples another water carve owns (`water_carve_overlap`);
- no terrain lies under the water (`water_carve_no_terrain`);
- the terrain rejects the patch (`water_carve_failed`);
- the terrain's saved carves are malformed (`water_carve_file_invalid`) or from a newer engine
  (`water_carve_file_version`); the file is kept as it is.

## editor.water_spline

```json
{"method":"editor.water_spline","params":{"op":"get","entity":4294967296}}
{"method":"editor.water_spline","params":{"op":"set_point","entity":4294967296,"index":1,"width":6,"depth":2,"speed":1.5}}
{"method":"editor.water_spline","params":{"op":"move_point","entity":4294967296,"index":2,"position":[12,0,3]}}
{"method":"editor.water_spline","params":{"op":"reverse","entity":4294967296}}
{"method":"editor.water_spline","params":{"op":"carve","entity":4294967296,"blend":"lower","falloff":4,"edge":0.2}}
{"method":"editor.water_spline","params":{"op":"drag","entity":4294967296,"handle":"width_right","index":1,"to":[0,0,3],"symmetric":true}}
{"method":"editor.water_spline","params":{"op":"remove","entity":4294967296}}
```

Parameters:

- `op` (required): `get`, `set_point`, `move_point`, `reverse`, `carve`, `drag` or `remove`.
- `entity` (required): the water spline entity.
- `index`: point index. `set_point` without it sets every point; `move_point` and `drag` need it.
- `width`: `set_point`; meters bank to bank, 0.1 to 500.
- `depth`: `set_point`; meters, 0 to 200. A lake's depth is spline-wide.
- `speed`: `set_point`; m/s along the point order, 0 to 6. Use `reverse` to turn the flow around.
- `position`: `move_point`; `[x,y,z]` in world space.
- `blend`: `carve`; `off`, `lower`, `set` or `raise`.
- `falloff`: `carve`; meters, 0 to 100.
- `edge`: `carve`; meters, 0 to 10.
- `handle`: `drag`; `width_left`, `width_right`, `depth` or `flow` on a river, `depth` on a lake or
  ocean edge.
- `to`: `drag`; the handle's world position at release.
- `symmetric`: `drag`; `true` widens both banks (the viewport's Alt).

A value outside its range is clamped and the result's `hints` says so.

Every op but `remove` returns the spline's view:

- `entity`, `kind` (`river`, `lake`, `ocean_edge`), `closed`.
- `points`: `[{index, position, width, depth, speed}]`, positions in world space.
- `valid`: whether a water body was built; `error`: `{code, message}` or `null`.
- `warnings`: `water_spline_step_raised: ...` when a very long spline needs a coarser step than
  0.5 m to stay within 4096 samples, `water_spline_uphill: ...` when a river ends higher than it
  starts.
- `step_m`: the resample step in meters.
- `flow_mid`: the surface flow `[x, z]` at the middle of the water, or `null`.
- `handles`: `[{name, index, position}]`.
- `carve`: `{state, blend, falloff, edge, terrain, rect, changed, code, message}`; `state` is
  `off`, `applied`, `stale`, `previewing` or `refused` (then `code` and `message` say why), `rect`
  is `[col_start, row_start, col_end, row_end]` and `changed` counts the samples the carve owns.
- `changed`: whether the op changed the spline; `hints`: clamp and direction notes.

`remove` deletes the spline in one undo step and returns `{entity, removed, changed}`.

Spline errors (`error.code`, no water built until fixed):

- `water_spline_too_few_points`: a river or ocean edge needs 2 points, a lake 3.
- `water_spline_self_intersects`: a lake's outline crosses itself.
- `water_spline_degenerate`: points coincide, or the curve has no length.
- `water_spline_invalid`: the derived body is out of the water body's limits.

Refusals (JSON-RPC errors with `data.code`):

| Code | When |
| --- | --- |
| `water_spline_missing` | the entity is not a water spline |
| `water_spline_bad_index` | `index` is out of range |
| `water_spline_handle_unknown` | `handle` is not one of this kind's handles |
| `water_spline_op_unknown` | `op` is not one of the ops above |
| `water_carve_blend_unknown` | `blend` is not `off`, `lower`, `set` or `raise` |
| `water_spline_feed_owned` | a DCC feed owns the entity |

## Panel

The Terrain panel's **Water spline** section shows the selected water spline's kind, point count,
error and warnings; edits a point's width, depth and speed (**Apply point**); reverses a river's
flow (**Reverse flow**); and sets the carve blend, falloff and edge (**Apply carve**), with the
carve state below.
