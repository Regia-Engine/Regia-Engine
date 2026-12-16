# Grid-block blockout

Create ▸ Blockout pushes and pulls equal cubes on a movable construction plane
(guide topic `grid-block`). Each cube is an ordinary blockout box brush, so
`editor.blockout_bake` is the bake. Push and pull are each one step on the
editor's shared undo stack. Plane, offset, cell size, group, cursor, face,
count and material are view state and are not undone.

The controls are keyboard buttons in Create ▸ Blockout. Theme tokens and
`appearance.ui_scale` size them. Their accessible names are the button labels.

## `editor.grid_block`

Required: `op` (`status`, `plane`, `cursor`, `push` or `pull`).

| Parameter | Meaning |
|---|---|
| `op` | `status` reads the cursor. `plane` and `cursor` store view state and do not undo. `push` adds cubes. `pull` removes them. |
| `plane` | `xz` (ground, normal +Y), `xy` (front, normal +Z) or `yz` (side, normal +X). Required when `op` is `plane`. Also sets the viewport grid plane. |
| `offset` | Whole cell steps of the plane along its normal. The plane passes through `normal * offset * step`. |
| `step` | Cube edge in meters. Greater than 0.00001 and at most 10000. Default 1. |
| `group` | Blockout group. Nonempty, at most 128 bytes. Default `Grid`. |
| `cell` | Three integers `i`, `j`, `k`. `i` follows the plane's first axis, `j` the second, `k` the normal. The cube covers `[i, i+1)` and the same on `j` and `k`. |
| `dir` | `+i`, `-i`, `+j`, `-j`, `+k` or `-k`. Default `+k`. |
| `count` | How many cubes this push or pull covers, 1 through 64. Default 1. |
| `material` | Face slot 0 through 255. Push stores it on the brush. Pull ignores it. Default 0. |
| `ray_origin` | Three finite numbers. Only with `ray_dir`, and only on `push` or `pull`. |
| `ray_dir` | Three numbers. A zero vector is refused. The call normalizes any other direction. |

On a successful call, any of `plane`, `offset`, `step`, `group`, `cell`, `dir`,
`count` and `material` that you send are stored. A failed push or pull stores
nothing. `status`, `plane` and `cursor` do not change undo depth.

`push` and `pull` without a ray cover `cell + s * dir` for `s` from 0 up to
`count`. A ray overrides `cell` and `dir` for that call only. It hits the nearest
grid cube in `group` whose entry is strictly closer than the construction plane.
Push then starts on the entered face's outward neighbor and steps outward.
Pull starts on the hit cube and steps inward. When no cube is closer, push uses
the plane hit and pull answers `grid_block_empty`. A parallel miss of both is
`grid_block_miss`. A ray that starts inside a cube does not count that cube.

A cell is occupied when an add box in the same group, with the same edge, an
identity rotation and a center on that cell, already exists. Push is
all-or-nothing: any occupied cell answers `grid_block_occupied` and changes
nothing. Pull removes every match of the listed cells in one undo step, or
answers `grid_block_empty` when any listed cell has no match. A group holds at
most 128 brushes of any shape.

The cube center is `plane_point + (i+0.5)*step*u + (j+0.5)*step*v + (k+0.5)*step*n`.
On the ground plane at offset 0 and step 1, cell `(0,0,0)` is centered at
`(0.5, 0.5, 0.5)`.

`status`, `plane` and `cursor` return `{ op, plane, offset, step, group, cell, dir, count, material, undo_depth }`.
`push` and `pull` add `entities`, `cells` and `centers`.

```json
{"method":"editor.grid_block","params":{"op":"plane","plane":"xz","step":1,"offset":0,"group":"Room"}}
{"method":"editor.grid_block","params":{"op":"push","cell":[0,0,0],"dir":"+k","count":2}}
{"method":"editor.grid_block","params":{"op":"pull","cell":[0,0,1],"count":1}}
{"method":"editor.blockout_bake","params":{"group":"Room","collider":false}}
```

## Errors

| Code | When |
|---|---|
| `grid_block_params` | Unknown `op`, a value of the wrong type, an unknown `plane` or `dir`, a ray field without the other, or a ray on `status`, `plane` or `cursor`. |
| `grid_block_limit` | `step`, `offset`, `cell`, `count` or `material` is outside its range, the center would pass 1e6 meters, the group would pass 128 brushes, or brush order does not fit. |
| `grid_block_invalid` | `group` is empty or longer than 128 bytes. |
| `grid_block_occupied` | Push would land on a cube that is already there. Nothing changes. |
| `grid_block_empty` | Pull's cell has no matching cube, including a pull that only hits the construction plane. |
| `grid_block_miss` | The ray hits neither a grid cube nor the construction plane. |

Hint on every error: see `book/agents/grid-block.md`. No saved format changes.
