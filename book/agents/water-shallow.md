# Shallow water around the camera

Water that runs over the ground: it goes around a rock, fills a pool, floods a street and drains again. It lives in a
square window around the camera (`regia_terrain::shallow_water`, spec `docs/specs/148-shallow-water.md`, ADR-16945).
It is **off by default**, and while it is off it creates nothing on the GPU.

**It is visual and local to one machine.** It is not lockstep, not replicated and not saved, and two machines may show
different water. For gameplay, ask `water.surface`, which does not know about this water.

The window is drawn with the look of the water body beside it: the same color, reflection, refraction and foam. It needs
one [water body](water.md) in the scene, because it has no look of its own. See [What is drawn](#what-is-drawn).

## How it behaves

- Each cell holds its ground height, its water depth and what flows out through its four sides. Water that leaves one
  cell enters the next, so none is lost inside the window.
- The window moves with the camera in jumps of 8 cells. Water that stays inside keeps its place. Water that leaves the
  window is forgotten, and new cells start dry or at `rest_level`.
- Deep water needs short steps. When a frame would need more than `max_substeps`, the water runs slower than it
  should and `limit_hits` counts it. Use larger cells or more substeps if that matters.
- The ground is the terrain under the camera. A runtime edit changes only the cells it touches, and the water on them
  keeps its volume. Without a terrain the ground is flat at height 0.
- The sea, seepage, wet sand and the rest of the world are connected with switches: see
  [Coupling to the world](#coupling-to-the-world).
- The water moves with the water clock, so it holds still while `water.set` holds the clock.

`regia_terrain::WaterPlugin` adds it. An app without the water plugin can add `ShallowWaterPlugin` alone.

## `water.shallow_state`

Reports the switch, the window and the counters. Works without the plugin and then answers `plugin: false`.

```text
water.shallow_state {"readback": true}
```

- `readback` (boolean, default `false`): also read `volume_m3`, `wet_cells`, `soaked_m3` and `budget` from the GPU. This
  waits for the GPU and stalls the frame. Without it they are `null`.
- `point` (`[x, z]`): also report the water at this world position as `point`. Implies `readback`.

| Field | Meaning |
|---|---|
| `enabled` | The switch. |
| `status`, `reason` | `off`, `waiting` (no GPU device yet), `running`, `failed` or `unsupported`, and why for the last two. |
| `deterministic_sim_path` | Always `false`. |
| `config` | The settings, with the list of `sources`. |
| `window` | `origin` (world index of the first cell), `bounds` (`[min_x, min_z, max_x, max_z]`, m) and `datum` (the height that stored ground is measured from, m); `null` while it is not running. |
| `cells` | Cells in the window. |
| `substeps`, `substep_seconds` | How the last frame was split. |
| `max_depth` | Deepest water (m), a few frames old. |
| `limit_hits` | `capped_frames`: frames that wanted more substeps than allowed. `limited_faces`: cell sides whose flow was held back, summed over all substeps. |
| `volume_m3`, `wet_cells` | Water in the window and cells deeper than 0.1 mm, with `readback`. |
| `owners` | Who has the water at the shore. `shallow`: the area this window owns, `[min_x, min_z, max_x, max_z]`, or `null` without `own_shore`. `swash`: the four corners of the swash strip, or `null` while it is off. Where both cover a place, `shallow` has it. |
| `edited_cells` | Cells that read their ground again after an edit, counted since the window started. |
| `soaked_m3` | Water that seeped through the ground, with `readback`: negative when it soaked away, positive when it came up. |
| `budget` | Where the water came from and went since the window was filled (m³), with `readback`: `start`, `stored`, `sources`, `borders`, `sea` (the strip at the sea's border), `soaked`, `moved` (with the window) and `error`, the part that the others do not explain. |
| `point` | With `point`: `depth` (m), `height` of the surface (world height, `null` on dry ground) and `owner` (`shallow`, `swash` or `ocean`). |
| `gpu_bytes` | GPU memory the water holds; 0 while off. The drawing counts its own. |
| `drawing` | What the last frame drew, or `null` while the window is not drawn: `drawn_cells`, `triangles`, `pipelines` (made since the drawing was switched on), `gpu_bytes`, `gpu_ms` and `gpu_ms_pixels`. `gpu_ms` is the time of the last measurement and `null` before one: switch it on with `water.set {"gpu_timing": 30}`. |
| `sediment` | [Suspended, deposited and removed volumes](#inspect-a-column) in cubic meters, or `null` before a copy is available. |

## `water.shallow_set`

Turns the water on or off and changes its settings. Every field is optional and all of them are checked before any is
applied. Returns the settings `before` and `after`.

```text
water.shallow_set {"enabled": true, "size": 256, "cell_size": 0.5, "manning": 0.03, "borders": ["open", "open", "open", 1.5]}
```

- `enabled` (boolean): run the water. `false` frees everything it holds.
- `size` (integer): cells per side, a multiple of 16 from 32 to 1024 (default 256).
- `cell_size` (number): cell side in meters, 0.1 to 8 (default 0.5).
- `manning` (number): roughness of the ground, 0 to 1 (default 0.03). Tall grass is about 0.1.
- `max_substeps` (integer): most substeps in one frame, 1 to 32 (default 8).
- `borders` (array of 4): the −X, +X, −Z and +Z sides. `"closed"` is a wall, `"open"` lets water out and never in
  (default), and a number is the world height of the water outside, which flows in when it is the higher one.
- `rest_level` (number or `null`): world height of the water that cells start with. `null` starts them dry (default).
- `coupling` (object): the fields of [Coupling to the world](#coupling-to-the-world) to change. The others stay.
- `sediment` (object) controls [sand and soil transport](#carrying-sand-and-soil), settling and cloudiness.

A new `size`, `cell_size` or `rest_level` starts the water again. The other fields apply to the running water.

## `water.shallow_source`

Adds rain, a spring or a drain, or removes one. At most 16. Returns the list of `sources` and the `added` or `removed`
id.

```text
water.shallow_source {"kind": "spring", "center": [12.0, -4.0], "radius": 2.0, "rate": 0.05}
```

```text
water.shallow_source {"remove": 1}
```

- `kind` (string): `rain` falls on every cell, `spring` adds water inside a disc, `drain` takes water out of one.
- `rate` (number): depth added or removed per second, in m/s, zero or more. Rain of 10 mm an hour is `2.8e-6`.
- `center` (`[x, z]`) and `radius` (m): the disc. Required for a spring or a drain, refused for rain.
- `remove` (integer): id of the source to take away. Pass it alone.

## Coupling to the world

`water.shallow_set` takes these fields in `coupling`. Only `ground` is on by default.

| Field | Default | Meaning |
|---|---|---|
| `ground` | `true` | Terrain edits change the ground under the water. |
| `sea` | `false` | The sea stands at the window's border. Waves pass out and the tide comes in. |
| `sea_sides` | all `true` | Sides the sea may stand at: −X, +X, −Z, +Z. The others keep their `borders` rule. |
| `sea_level` | `null` | World height of the still sea: **the tide**. `null` takes the level of the terrain's water plane. |
| `strip_cells` | 16 | Width of the strip that blends the sea into the window, 1 to 32 cells. |
| `soak` | `false` | Water above the sea's level soaks away, and ground below it fills through the sand. |
| `soak_rate` | 0.0002 | Seepage in m/s, 0 to 0.05. Medium sand is about 0.0002 and coarse gravel 0.01. |
| `soak_layers` | `{}` | Seepage by terrain layer, for example `{"gravel": 0.01, "clay": 0}`. Replaces the whole list. |
| `own_shore` | `false` | The window owns the shore inside its bounds. The swash is not drawn there and feeds the window's border instead. |
| `query` | `false` | The visual water query of the engine answers from this window. `water.surface` and buoyancy never do. |
| `wetness` | `false` | Ground that the water covered stays dark and dries slowly. |
| `sand_angle` | `false` | Wet sand slumps at another angle. **This changes terrain edits on this machine: leave it off in a networked game.** |
| `bodies` | `false` | Bodies that the game lists in `ShallowDiscs` push the water, at most 16. |

- With `sea`, the first frame fills all ground below the sea's level, also a basin that the sea could not reach.
- A pool above the sea sinks at the seepage rate of its ground, in m/s, and slower in the last 0.25 m above the level.
- `wetness`, `sand_angle` and `query` copy the water back from the GPU about four times a second. Keep the window at 512
  cells or less with them.
- With `own_shore` on, the swash disappears inside the window and the window draws the shore. With it off, the
  water is computed and not drawn (`drawing` is `null`): the sea and the swash keep the shore.

### Example: dig at the shore and let the tide in and out

The terrain has its shore near `[0, 0]`, its water plane at 0, and sand at `[4, 0]` that lies 0.4 m high. The rate here is
faster than real sand, so that the hole fills within a minute.

```text
water.shallow_set {"enabled": true, "coupling": {"sea": true, "sea_level": 0.0, "soak": true, "soak_rate": 0.01}}
terrain.deform_begin {"region": {"kind": "circle", "center": [4.0, 0.0], "radius_m": 3.0}}
terrain.deform_submit {"op": "dig", "center": [4.0, 0.0], "radius_m": 2.0, "depth_m": 1.2, "falloff": "flat"}
terrain.deform_commit {}
water.shallow_state {"point": [4.0, 0.0]}
```

`edited_cells` has gone up and `point.depth` is still near 0. Raise the tide, let the game run for a minute and ask
again:

```text
water.shallow_set {"coupling": {"sea_level": 0.5}}
water.shallow_state {"point": [4.0, 0.0]}
```

`point.height` is now close to 0.5. Lower the tide below the bottom of the hole and the water leaves through the sand:

```text
water.shallow_set {"coupling": {"sea_level": -1.5}}
water.shallow_state {"point": [4.0, 0.0]}
```

`point.depth` goes to 0, `soaked_m3` is negative and `budget.error` stays near 0.

The same dig without a GPU, drawn as a row of maps:
`cargo run --release -p beach_lab -- --tide --out beach_lab_tide.png`.

## What is drawn

- The surface has the look of the nearest water body, and the sea comes first where there is one. Change that body's look
  with `water.set {"look": ...}` and the window follows.
- The edge of the water is found inside a cell, from the depth and the ground, so it does not follow the grid.
- At the window's border the sea fades into the flowing water across `strip_cells`. A wider strip hides more of the change.
- Foam grows where the water runs fast or runs together. It moves with the water and is gone after some seconds.
- Far parts of the window have a coarser mesh. The Low tier makes it coarser sooner.
- Three debug views show what the window does. Pick one with `water.set {"debug": "depth"}`:

| View | Shows |
|---|---|
| `depth` | Water depth: black at 0, half bright at 1 m. |
| `velocity` | Speed along X in red and along Z in green, one half being still, and the speed in blue. |
| `owner` | Who draws the water: the window in green, every other water body in blue. |

### Example: check the picture of a shore

Hold the clock so that two pictures show the same moment. The first call lets the water run in.

```text
water.shallow_set {"enabled": true, "coupling": {"sea": true, "own_shore": true}}
water.set {"running": false}
seeing.screenshot {}
water.set {"debug": "owner"}
seeing.screenshot {}
water.shallow_state {}
```

In the second picture the shore inside the window is green and the open sea is blue. `drawing.drawn_cells` is above 0. If it
is 0 or `drawing` is `null`, look at `status` first, then check that the scene has a water body and that the camera is
near the shore. Set `{"debug": "off", "running": true}` when you are done.

A row of plates of a beach with fixed cameras: `cargo run --release -p beach_lab -- --shallow --out beach_lab_shallow.png`.

## Error codes

| Code | Meaning |
|---|---|
| `water_shallow_bad_params` | A parameter has the wrong type or a value that is not allowed, or `coupling` names a field that does not exist. Nothing was changed. |
| `water_shallow_no_plugin` | `water.shallow_set` or `water.shallow_source` in an app without the plugin. |
| `water_shallow_no_source` | No source has the id in `remove`. |
| `water_shallow_readback` | The GPU did not return the water. |
| `F0002` | A number is outside the limits that `agent.schema` lists for the method. |
| `water_shallow_no_sediment` | The requested sediment settings have no matching live layer. Wait for a rendered frame after enabling the water and sediment. |
| `water_shallow_no_terrain` | The window sampled a flat fallback or the terrain has gone away. |
| `water_shallow_bake` | The patch exceeded the undo budget, the active layer refused the stroke, or the resulting terrain would exceed the cap. |

## Carrying sand and soil

Moving water, a moving body and a fresh cut in wet ground can all cloud the water. Slower reaches
collect deposits and still water clears. The offset changes the visible depth and shoreline.
It leaves collision, navigation and the terrain heightfield alone until you explicitly bake it.

### Turn on sediment

The sediment switch starts off independently of shallow water. For a shallow pool, put the camera near
the world origin over ground at 0 m and add a water body at 0.8 m. Let the window own the shore and
add a spring to move the water. Turn on `bodies` for moving body discs and `ground` for disturbances
from digs.

```text
water.shallow_set {"enabled":true,"rest_level":0.8,"coupling":{"own_shore":true,"ground":true,"bodies":true},"sediment":{"enabled":true,"material":"sand","layers":{"cliff":"rock","bank":"soil"},"relaxation_rate":0.01}}
water.shallow_source {"kind":"spring","center":[3.0,0.0],"radius":1.5,"rate":0.2}
```

Omitted fields keep their values. Supplying `layers` replaces the map. The strongest procedural terrain layer
selects the material. Rock resists pickup and can still collect transported grains.

| Sediment field | Default | Effect |
|---|---|---|
| `material`, `layers` | `"sand"`, `{}` | Choose `sand`, `soil` or `rock` by name. |
| `capacity` | 0.025 | Carrying depth per unit speed and slope, from 0 to 1. |
| `pickup_rate` | 2 | Approach to capacity on sand, 0 to 100 per second. Soil picks up at a quarter of this rate. |
| `settling_rate` | 0.6 | Excess suspension decays exponentially at 0 to 100 per second. In still water, about 55% remains after one second at the default rate. |
| `relaxation_rate` | 0.01 | Visible relief returns toward the authored bed at 0 to 10 per second. Zero preserves it. |
| `turbidity` | 180 | Multiplier on suspended volume fraction, 0 to 10,000. The resulting optical load is capped at 4. |

### Inspect a column

Run a few frames, then inspect the water one meter from the spring.

```text
water.shallow_state {"point":[4.0,0.0]}
```

The top-level `sediment` object reports cubic meters. Expect `suspended + dropped + exported - removed`
to equal `error`, close to zero. Dropped and removed volumes are the positive and negative parts of
net exchange at each cell. `exported` is the signed balance left behind when the window moves.
Relaxation changes the visible offset independently of that balance. A point includes `suspended_m`,
`offset_m` and `optical_load`. A point or `readback:true` waits for a fresh GPU copy. Without one,
the totals use the latest background copy and are null while unavailable.

### Apply a terrain edit with `water.shallow_sediment_bake`

```text
water.shallow_sediment_bake {"cap_m":0.02}
```

This requires scene edit access and waits for the GPU. It applies at most 2 cm of the current
visible offset per terrain sample in the window, on the active terrain edit layer if present.
`cap_m` is required, greater than zero and at most 0.1 m. The reply contains `entity`, `cap_m`,
the number of samples `changed` and `undoable`. A change records one undo step and clears the
sediment layer, including any excess above the cap. An empty edit leaves it in place.
If the active layer refuses the change or composition would exceed the cap, the terrain,
its edit generation and the sediment all stay as they were.
Undo restores the authored heights. It does not rewind the water.

Invalid sediment fields and caps use `water_shallow_bad_params` or the schema range error
`F0002`. Baking can also return `water_shallow_no_plugin` or `water_shallow_readback`.
