# Grow region select

One seed grows into a connected region, and the region is then moved, copied, turned or scaled as one (ADR-16820).
The seed is a terrain cell, a scatter instance, a voxel or a splat. The region takes connected neighbors until a rule
stops it. The same scene, seed and rules always give the same members, in the same order.

## Seeds

| `seed` | Grows over |
|---|---|
| `{ "kind": "terrain", "cell": [column, row] }` | The height samples of a terrain. `"at": [x, z]` (world meters) names the nearest sample instead of `cell`. `entity` picks the terrain; it can be left out when the level has one. |
| `{ "kind": "scatter", "entity": id }` | The mesh instances placed as level entities. |
| `{ "kind": "scatter", "class": name, "id": id }` | The painted scatter instances of one class. `entity` picks the terrain, as above. |
| `{ "kind": "voxel", "entity": id }` | The grid blocks (cube blockout brushes) on the seed block's lattice, in its blockout group. |
| `{ "kind": "splat", "index": n }` | The points of the editable splat set (`GrowPoints`). |
| `null` | Nothing: clears the group. |

Painted scatter ids use all 64 bits, so the reply lists them as text. `id` takes a number or that text.

## Rules

Every rule is optional. A rule left out of `rules` keeps its default, and `null` turns it off (for `label`, `false`).
The defaults are fixed per kind; they do not follow what the editor window shows.

| Rule | Stops at | Terrain | Scatter | Voxel | Splat |
|---|---|---|---|---|---|
| `label` | another label (see below) | `true` | `true` | `true` | `true` |
| `height_step` | a height step between neighbors over this many meters | 1 | 1 | off | 1 |
| `normal_angle` | an angle between neighbor normals over this many degrees | 30 | 30 | off | 30 |
| `max_distance` | members farther than this from the seed, in a straight line (meters) | 50 | 50 | 50 | 50 |
| `link_distance` | how far apart two members still connect (meters) | not used | 4 | not used | 0.25 |

A limit includes its own value: a step of exactly `height_step` still connects. `link_distance` cannot be turned off.

| Kind | Neighbors | Label | Normal |
|---|---|---|---|
| Terrain | The 4 samples beside it | The paint layer with the largest weight (the lowest layer on a tie) | The slope of the height field |
| Scatter | Instances within `link_distance` | The mesh; painted instances of a class share one | The instance's up axis |
| Voxel | The 6 blocks that share a face, and blocks in the same cell | The material | The sum of the directions to its empty neighbor cells |
| Splat | Points within `link_distance` | The point's semantic label | The thinnest axis, either way round |

## Agent methods

| Method | What it does |
|---|---|
| `editor.select_grow { seed, rules?, limit? }` | Grows the group and keeps it as the current group. `limit` caps how many member ids the reply lists (default 4096, at most 1048576); `count` is always the full number. For kinds whose members are entities, the editor selection becomes the group. Not an undo step. |
| `editor.grow_transform { op?, translate?, rotate?, scale?, pivot?, limit? }` | Edits the current group as one undo step. `op` is `move` (default) or `copy`. `translate` is `[x, y, z]` in meters. `rotate` is `{ "axis": "x" \| "y" \| "z", "degrees": d }` with `y` as the default axis. `scale` is uniform, 0.01 to 100. `pivot` defaults to the middle of the group's bounds. |

Results:

- `editor.select_grow` answers `{ kind, count, members, truncated, bounds: { min, max } }`. Terrain members are
  `[column, row]`. A terrain or painted group adds `terrain`, a painted group adds `class`. A cleared group answers
  `kind: null` and `count: 0`.
- `editor.grow_transform` answers the same for the group after the edit (after `copy`, the copies), plus `changed`.
  An edit that changes nothing answers `changed: false` and adds no undo step.

`editor.undo` restores the exact state from before the edit, and the group with it.

What an edit can do depends on the kind:

| Kind | Limits |
|---|---|
| Terrain | Turns about Y only. X and Z translation rounds to whole cells. Heights and paint move with the cells, `move` fills the ground it leaves from its surroundings, and what lands outside the terrain is cut off. Terrain holes and painted scatter stay where they are. |
| Painted scatter | Turns about Y only and stays on the ground, so `translate` must have a `y` of 0. Moved and copied instances get new ids. |
| Voxel | Translation rounds to whole blocks. A quarter turn at scale 1 keeps the blocks on the lattice; any other turn or scale leaves ordinary brushes. |
| Splat | Positions, rotations and scales change. Higher-order color bands are not turned. |

Errors (the reason is in the error's data, with a hint):

| Reason | When |
|---|---|
| `grow_seed` | The seed is malformed or names no existing member. |
| `grow_rules` | A limit is negative or not finite. |
| `grow_too_large` | The region passes 4194304 members. Add a rule or lower `max_distance`. |
| `grow_too_dense` | Too many pairs lie within `link_distance`. Lower it, or `max_distance`. |
| `grow_no_splats` | No editable splat set is loaded. |
| `grow_no_group` | `editor.grow_transform` without a grown group. |
| `grow_stale` | A member no longer exists. Grow again. |
| `grow_transform` | A value is not finite, out of range, or not possible for this kind. |
| `grow_outside_terrain` | Nothing of the group would remain on the terrain. |
| `grow_full` | The copy passes what the target can hold (128 brushes in a blockout group). |
| `grow_busy` | A stroke is running, or the active edit layer is locked or hidden. |
| `grow_edit` | The edit could not be applied, for example to a locked member. |

```json
{ "method": "editor.select_grow", "params": { "seed": { "kind": "terrain", "cell": [64, 48] }, "rules": { "height_step": 0.5, "max_distance": 20 } } }
{ "method": "editor.grow_transform", "params": { "op": "copy", "translate": [30, 0, 0], "rotate": { "degrees": 90 } } }
{ "method": "editor.select_grow", "params": { "seed": null } }
```

## In the editor

Turn on **Grow select** in the viewport toolbar. Its window picks the kind and the rules.

| Mouse / key | Effect |
|---|---|
| Click | Grow from what is under the pointer |
| Drag | Edit the group live: move, rotate or scale, as the window's **Drag** says |
| Shift at the start of a move drag | Move up and down |
| Ctrl while rotating | Turn in steps of 15 degrees |
| Escape | Cancel the running drag; without one, leave the tool |

**Copy** makes a drag place a copy. The window also applies typed values with **Move group** and **Copy group**. Every
drag and every button is one undo step.

## Tests

- `cargo test -p regia_editor --test grow_region_select`: each rule on a small fixture per kind, equal results over two
  runs, undo and redo of every edit, and the agent methods with their errors.
- `cargo test -p regia_editor --lib grow_select` (graph walk, limits and transforms).
