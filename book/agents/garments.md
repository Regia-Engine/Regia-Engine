# Garments (agents)

A garment is clothing made of several cloth layers that a character wears: a shirt under a coat, the stitches between
them, the parts of the body they rest on. It lives in a `.garment.ron` file. On an entity it is a `GarmentSim`
component; in a level file it is a `GarmentSimSource`.

The methods are the `physics.cloth_*` ones of [Cloth and ropes (agents)](cloth.md), plus `cloth.tear_get` and
`cloth.tear_set` of [Cloth tearing (agents)](cloth-tearing.md) for stress-guided re-meshed tearing on XPBD garments.
This page says what they do on a garment, which solver a garment runs on, and which files belong to it. The component
itself, with a code example, is in [Cloth and ropes](../user-guide/cloth.md#a-garment-on-a-character).

## Address a garment

A garment has no entry in the list of cloth solvers. `physics.cloth_inspect` lists it after them, with `kind`
`"garment"` and the name `garment:<entity id>`. As a `target` give either that name or the entity:

```json,ignore
physics.cloth_inspect {"target": {"entity": 4294967301}, "check_intersections": true}
physics.cloth_inspect {"target": {"name": "garment:4294967301"}, "particles": {"from": 0, "count": 8}}
```

| Method | On a garment |
|---|---|
| `physics.cloth_inspect` | The row described below. |
| `physics.cloth_set_params` | `solver`, `learned_iterations`, `dat`, `learned_max_distance` and `fabric`; `null` gives one back to the file. |
| `physics.cloth_fabrics` | Lists the fabrics ([Fabrics](#fabrics)). |
| `physics.cloth_reset` | The next fixed step puts it on the pose of its character, at rest, and lets it try its solver again after a fault. |
| `physics.cloth_set_budget` | Limits the learned solver for all garments together. |
| `physics.cloth_preview` | Simulates the text of a `.garment.ron` without a scene ([Garment preview](cloth.md#garment-preview)). |
| `physics.cloth_stats`, `cloth_pin`, `cloth_unpin`, `cloth_wind`, `cloth_step`, `cloth_set_layers`, `cloth_health`, `cloth_edit_map` | Do not see garments. A target answers `F0003` with reason `cloth_not_found`. Garments step with the game: use `play.step`. Pins, layers and maps are in the file. |

A garment takes the global wind of `physics.cloth_wind` without a target, and the scene wind.

The row of a garment has the fields of every solver and these in `instance`:

| Field | Meaning |
|---|---|
| `entity`, `asset` | The entity and the name in the garment file. |
| `owner` | The entity with the skeleton that the garment follows, or `null` when it follows its own transform. |
| `distance` | Meters from the camera to the character, 0 without a camera. |
| `garment_lod` | The LOD of the garment file in use, 0 being the file itself. |
| `visible` | Whether it is drawn. A hidden garment does not step and takes no budget. |
| `problem` | `{ code, message }` of what keeps it from running as asked, else `null`. |

A garment that does not run at all is in `failed` with an `error` code and a `message`.

## Why a garment runs on another solver

A garment runs on one of three solvers. `fallback_level` is their number:

| Level | `solver` | What it is |
|---|---|---|
| 0 | `learned_gpu` | A small trained network on the graphics device takes the solver's steps. Needs a trained model and a capable device. |
| 1 | `xpbd` | The CPU solver that other cloth uses. Needs nothing. |
| 2 | `skinned` | No simulation: the garment follows the skeleton. |

The learned solver is compiled in by the `cloth-gpu` feature of `regia_physics`, which the `client` feature of
`regia_framework` turns on.

The file or `physics.cloth_set_params` asks for `auto`, `learned_gpu`, `xpbd` or `skinned`. `auto` takes the learned
solver where all limits allow it. `learned_gpu` does too but ignores the distance limit and the model's range. When a
garment runs below what it asked for, `fallback_reason` says why:

| Reason | Cause | What to do |
|---|---|---|
| `device_unsupported` | No graphics device, or one without the compute limits the learned solver needs. | Nothing; XPBD is the solver there. |
| `model_unavailable` | The garment asks for the learned solver and has no trained model loaded. | Name a model in the file. |
| `clothnet_invalid`, `clothnet_unsupported_version`, `clothnet_hash_mismatch` | The model file was refused. | Restore the file, or pick it again in the Cloth panel. |
| `garment_outside_model_domain` | A material value is outside the range the model was trained on. `problem.message` names it. | Change the value, or ask for `learned_gpu` by name and check the result yourself. |
| `distance` | Too far away: past `learned_max_distance` (15 m) for the learned solver, past `off_distance` (60 m) for XPBD. | Expected. Limits have a margin of 10 % so that a garment at the edge does not flip. |
| `character_cap` | Nearer characters take every learned place. | Raise `max_learned_characters`. |
| `gpu_budget` | The learned garments took more GPU time than allowed. Iterations go down first, then the farthest garment. | Raise `max_gpu_ms`, or lower `learned_iterations`. |
| `particle_budget` | Nearer cloth takes every particle of the CPU cloth budget. | Raise `ClothBudget`, or give the garment a coarser LOD. |
| `nan_guard`, `explosion_guard` | A step gave numbers that are not finite, or moved a vertex too far. The garment was put on its pose and moved one level down. It stays there until it is reset. | Look at the garment's stiffness and stitches, then `physics.cloth_reset`. |

A change of level keeps the motion: positions and velocities carry over and the output blends for 10 fixed steps. One
garment's fault does not touch the others. Game code reads each change as a `ClothFallbackChanged { entity, from, to,
reason }` message.

Moving a character with the `Teleport` marker, or farther than the garment's `teleport_distance` in one step, puts the
garment on the new pose instead of dragging it there. A garment put on a character that was spawned in the same
frame starts where the character stands when that frame ends.

## Fabrics

A fabric says what a layer is made of, in the units that fabric data sheets use. The solver turns them into its own
values for the mesh at hand, so a finer mesh or more substeps do not make the cloth stiffer or softer.

| Value | Unit | Meaning |
|---|---|---|
| `weight` | g/m² | Mass per area. |
| `bending` | µN·m | Bending stiffness. A higher value drapes in fewer, wider folds. |
| `stretch_warp`, `stretch_weft` | N/m | Force per width that would double the length, along and across the fabric. |
| `shear` | N/m | Resistance to pulling the weave out of square. |
| `poisson` | 1 | How much it narrows when pulled, 0 up to 1. |
| `hysteresis` | mN | Moment per width lost when a fold opens again. A higher value keeps creases. |
| `interlining` | | `{ weight, bending }` of a sheet fused to the layer, or `null`. Both add to the fabric's. |

The warp runs along the second axis of the layer's pattern (`v`), the weft along the first (`u`).

### `physics.cloth_fabrics`

Lists the named fabrics: `light_cotton`, `cotton_jersey`, `silk`, `wool_suiting`, `wool_coat`, `denim` and `leather`.

*Read, does not mutate.* It needs no `ClothPlugin`.

| Param | Type | Required | Default and limit |
|---|---|---|---|
| `edge_length` | number | no | edge length of the garment's mesh in meters, above 0; adds `garment_maps` to each row |

Result: `{ units: { <value>: <unit> }, fabrics: [{ name, about, weight, bending, stretch_warp, stretch_weft, shear,
poisson, hysteresis, garment_maps? }] }`.

`data.reason`: `cloth_bad_param` (an `edge_length` that is not a number above 0).

```json
physics.cloth_fabrics {"edge_length": 0.02}
```

`garment_maps` has the `density`, `tri_ke`, `tri_ka` and `edge_ke` values that come closest in a `.garment.ron`. The file
has no place for the difference of warp and weft, for shear on its own, for hysteresis or for interlining, so a garment
loses those when only its maps are filled. `edge_ke` belongs to that edge length: fill the maps again after remeshing.

### Put a fabric on a garment

`physics.cloth_set_params` takes `fabric` on a garment that runs. It holds all seven values, keeps the motion, and lasts
until the garment is gone or `null` gives the file's values back. It works on the `xpbd` solver.

```json
physics.cloth_set_params {"target": {"entity": 4294967301}, "patch": {"fabric": "denim"}}
physics.cloth_set_params {"target": {"entity": 4294967301}, "patch": {"fabric": {"name": "wool_coat", "bending": 60.0, "interlining": {"weight": 45.0, "bending": 30.0}}}}
physics.cloth_set_params {"target": {"entity": 4294967301}, "patch": {"fabric": {"layers": {"shell": "wool_coat", "lining": "silk"}}}}
physics.cloth_set_params {"target": {"entity": 4294967301}, "patch": {"fabric": null}}
```

An object without a `name` needs all seven values. With `layers`, a layer that is left out keeps the values of its file.

## Sew and freeze

`physics.cloth_preview` with `sew: true` starts with the pieces where `meshes` has them, apart from each other. The
stitches pull them together without gravity. When every gap is below 0.5 mm gravity comes on and the garment settles.

```json,ignore
physics.cloth_preview {"garment": "<text of the .garment.ron>", "meshes": ["<front>", "<back>"], "steps": 600, "fabric": "light_cotton", "sew": true, "freeze": ["back"]}
```

`sew` in the result is `{ phase, gap_m, stitches, closed_at_step }`. `phase` is `closing`, `settling` or `settled`;
`gap_m` is the widest seam gap, and `closed_at_step` the step at which gravity came on, or `null`. A seam that something
blocks stays in `closing`.

`freeze` names layers that hold still. The others collide with them and are sewn to them. Use it to sew one piece again
without disturbing the pieces that have settled. A tool in its own process has the same calls on `ClothPreview`: `sew`,
`sew_report`, `freeze`, `thaw` and `frozen`.

## What garments do not do

- They never push rigid bodies, and the physics digest, network snapshots and saves do not contain them. Two players
  may see different folds. Do not base game rules on them.
- The learned solver has no contact with the body or between layers yet: pick `xpbd` where cloth must stay outside the
  body.
- The volumetric trim (`tets`) is simulated and has no mesh to draw.
- The engine ships no trained model.

## The Cloth panel

The editor's **Cloth** panel opens a `.garment.ron` like a cloth file, with the same methods
([call reference](cloth.md#editor-cloth-inspector-and-paint-mode)). For a garment, `source` in
`editor.cloth_panel_state` has `solver`, `params`, `dat`, `model`, `models` (the `.clothnet.bin` files beside it),
`layer`, `layers`, `lods`, `maps` and `fabric` (the fabric whose values the active layer has, else `null`).
`editor.cloth_panel_edit` takes these too:

| Param | Meaning |
|---|---|
| `layer` | The layer that paint, the selection and the color ramp work on, by name. It stays active. |
| `solver` | `auto`, `learned_gpu`, `xpbd` or `skinned`. |
| `learned_iterations` | Iterations per substep of the learned solver, 1 to 30. |
| `dat` | Whether the learned solver shortens steps that would pass through a triangle. |
| `model` | The trained `.clothnet.bin`, relative to the garment. Its hash goes into the file. `null` removes it. |
| `fabric` | A [fabric](#fabrics) name. Fills the `density`, `tri_ke`, `tri_ka` and `edge_ke` maps of the active layer for its mesh, as one undo step. In the panel: the **fabric** list under the layer. |

```json,ignore
editor.cloth_panel_edit {"path": "clothing/coat.garment.ron", "solver": "xpbd", "layer": "coat", "save": true}
editor.cloth_paint_stroke {"points": [[0.0, 1.4, 0.1]], "map": "attach", "value": 1.0, "radius": 0.05}
```

A trained model that changed on disk is reported as `clothnet_hash_mismatch` until you pick it again. The preview uses
the garment's own body shapes, not the colliders of a character in the level.

## Files

| File | Role | Status |
|---|---|---|
| `.garment.ron` | The garment source: layers, maps, stitches, body shapes, solver settings, LODs. | Read, checked, written and simulated. |
| `.clothnet.bin` | A trained model of the learned solver. The garment names it with its BLAKE3 hash. | Read and checked against the hash; written and evaluated by `regia cloth train` / `evaluate`. |
| `.garment.bin` | A cooked garment for shipped games. | Planned. Nothing reads or writes it yet, so a shipped game builds its garments in code and adds them to `GarmentLibrary`. |

Training and evaluating a model with `regia cloth train` and `regia cloth evaluate` is documented in
[Train and measure the learned cloth model](cloth.md#train-and-measure-the-learned-cloth-model). The formats, their
limits and their units are in `docs/formats/garment.md`.

## Error codes

These come as `data.reason` of a method, in `failed[].error`, or in `instance.problem.code`:

| Code | Meaning |
|---|---|
| `garment_asset_invalid` | The file does not parse or a value is out of range; the message names the field. |
| `garment_unsupported_version` | The file is newer than this build reads. |
| `garment_bad_layer`, `garment_bad_stitch`, `garment_bad_pattern` | A layer, a stitch or weld, or a pattern rest shape is not usable. |
| `garment_bind_no_skeleton` | The garment pins to joints or has body shapes, and there is no skeleton. |
| `clothnet_invalid`, `clothnet_unsupported_version`, `clothnet_hash_mismatch` | The trained model is damaged, too new, or not the file the garment was made with. |
| `cloth_gpu_unavailable` | `solver: "learned_gpu"` was asked for where the device cannot run it. |
| `cloth_fabric_unknown` | No fabric has that name. The message lists the names. |
| `cloth_sew_no_seams` | Sewing was asked for a garment without a stitch that can close. Welded stitches are closed already. |
| `garment_not_built` | The entity names a garment that has no solver yet. Run a fixed step and inspect again. |
| `cloth_solver_fault` | A guard undid a step; the message says which. |

## Checks agents run

- **It runs:** `physics.cloth_inspect`: the garment is in `solvers`, `problem` is `null`, `nan_faults` is 0.
- **No layer passes through another:** let it settle with `play.step`, then `check_intersections: true`:
  `intersections` is 0 on `xpbd`.
- **It repeats:** run the same scripted session twice and compare `replay_digest` at the same `steps`. For
  `learned_gpu` use the same device.
- **The budget works:** with two garments on `learned_gpu`, `physics.cloth_set_budget {"max_learned_characters": 1}` and
  `play.step`: the farther one is on `xpbd` with `character_cap`, the nearer one did not change.
- **A fault stays local:** after a `nan_guard`, `nan_faults` of that garment is above 0 and the other rows are as
  before. `physics.cloth_reset` and `play.step`: it is back on its solver.
- **It weighs what it should:** `physics.cloth_preview` with a `fabric`: `layer_mass_kg` of a layer is its area times
  `weight` / 1000.
- **The seams close:** the same with `sew: true`: `closed_at_step` is a number, `gap_m` is below 0.001 and `torn` is 0.
- **It follows a teleport:** move the character with the `Teleport` marker, step once: `bounds_min` and `bounds_max` are
  around the new place.
