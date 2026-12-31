# WFC tile sets

`procgen.wfc_generate` solves a versioned socket tile set in memory. It does not read or write
the world. The call is read-only and heavy. At most 65536 cells and 2048 tiles.

The tile set is the content format `wfc-tileset` (`.wfctiles.ron`, version 1). The same object
is the `rules` parameter. `regia upgrade-project` migrates a versionless file (version 0) into
version 1.

```json
{"method":"procgen.wfc_generate","params":{"rules":{"format_version":1,"dimensions":2,"match_mode":"same","tiles":[{"name":"grass","weight":6,"sockets":{"east":"0","south":"0","west":"0","north":"0"}},{"name":"road_ew","weight":1,"sockets":{"east":"1","south":"0","west":"1","north":"0"}}],"connections":[]},"size":[8,8],"seed":1,"periodic":false,"max_backtracks":10000,"fixed":[{"x":0,"y":1,"tile":"road_ew"}],"occupancy":{"cells":[[2,2,0]],"solid_tile":"grass"}}}
```

A successful call returns `size` (`[w, h, d]`), `seed`, `tiles` (one id per cell, x-fastest),
`names` (the tile name for each id) and `stats`.

`stats` fields:

- `seed` is the seed the call used.
- `cells` is the number of cells.
- `backtracks` is how many chronological backtracks the search used.
- `constrained_cells` counts cells pinned by `fixed` or `occupancy` (a cell pinned both ways counts once).
- `distinct_tiles` is how many different tile ids the grid contains.
- `rules_ok` is true when every adjacent pair satisfies the compiled socket rules.

A contradiction or a spent backtrack budget is an error. The error carries no partial grid.

## Parameters

`rules` (object, required) is a `wfc-tileset` version 1 document:

- `format_version` must be 1.
- `dimensions` is 2 or 3. A 2D set refuses a `size` whose depth is not 1.
- `match_mode` is `same` (default) or `edge`.
- `tiles` is a non-empty list of `{ name, weight?, sockets }`. Names are unique and non-empty.
  `weight` defaults to 1 and must be finite and greater than 0. Each orientation is its own tile.
- `sockets` is `{ east, south, west, north, up?, down? }`. Horizontal labels are read clockwise
  from the east, and `y` grows south. An empty `up` or `down` leaves that vertical side unconstrained.
- `connections` is an optional list of `{ a, b }`. In `same` mode an empty list lets equal labels
  meet, and a non-empty list replaces that rule. In `edge` mode a label meets the character-reverse
  of the facing label, and every listed pair is also allowed.

`size` (array, required) is `[width, height]` or `[width, height, depth]`.

`seed` (integer, optional) defaults to 0. The same `rules`, `size`, pins and `seed` give the same grid.

`fixed` (array, optional) is `[{ x, y, z?, tile }]`. `z` defaults to 0. A later entry replaces an
earlier one on the same cell. `tile` is a name in `rules.tiles`.

`periodic` (boolean, optional) wraps every axis when true. The default is false (fixed edges).

`max_backtracks` (integer, optional) is the chronological backtrack budget, from 0 to 1000000.
The default is 10000. 0 disables backtracking.

`occupancy` (object, optional) is `{ cells, solid_tile }`. `cells` is a list of `[x, y]` or
`[x, y, z]`. Those cells are pinned to `solid_tile` before `fixed` is applied, so a `fixed` pin
on the same cell wins. Use this to keep tiles that already exist in the level.

`tile_tags`, `border`, `count`, `path`, `max_restarts` and `block_repair_attempts` (optional) add
global border, count and path constraints on the solve request without changing `.wfctiles.ron` v1.
See [WFC global constraints](wfc-constraints.md) for schemas and examples.

## Errors

The handler reports invalid input and unsolved grids with `data.code` set to
`F0002`. Pass that code to `errors.explain`. Use `data.reason` to decide whether
to change the rules, the input or the search budget. A request rejected by the
dispatcher before it reaches the solver can lack a WFC reason.

- `wfc_bad_params` when the JSON shape is wrong, `size` asks for more than 65536 cells, or
  `rules.tiles` lists more than 2048 tiles.
- `wfc_tileset_invalid` when the tile set, a pin, or a level cell is rejected (bad version,
  dimensions, match mode, name, weight, unknown tile, or a coordinate outside the grid).
- `wfc_invalid_model` when the solver rejects the compiled model or the grid size.
- `wfc_contradiction` when no complete grid satisfies the sockets and the pins.
- `wfc_backtrack_limit` when the backtrack budget runs out before the search finishes.
- `wfc_unsatisfiable` when global `border`, `count` or `path` constraints are proven contradictory.
- `wfc_gave_up` when a global-constraint solve exhausts its bounded backtrack and restart budget.

For `wfc_backtrack_limit`, retry the same seed with a larger budget. A
`wfc_contradiction` means the search exhausted the possibilities. Check conflicting
pins and socket pairs before retrying. Neither case returns a partial grid.
The handler sets `data.hint` to `see book/agents/wfc-tiles.md`.

## Library

The same solve is `regia_procgen::wfc_tileset::generate`. It does not apply the 65536-cell cap.
`WfcGrid::validate` checks the adjacency rules after a successful solve. `solve_with_stats` on
the existing solver reports the backtrack count as `WfcRunStats`.
