# WFC global constraints (path, border and count)

`procgen.wfc_solve` and `procgen.wfc_generate` accept three solve-request global constraints —
**border**, **count** and **path** — alongside an optional **`tile_tags`** map (ADR-15977). The
`.wfctiles.ron` v1 tile-set format is unchanged: all constraints and tags live on the solve
request.

Constraints are enforced during propagation with AC-4 arc consistency, bounded chronological
backtracking, deterministic restarts (`max_restarts`, default 16, cap 1000) and bounded sub-block
repair (`block_repair_attempts`, default 8, cap 64). Same seed and same request always produce the
same grid.

## Selectors (`tiles`, `tags`, `sockets`)

Every `border`, `count` and `path` entry selects a tile subset using one or more of:

- `tiles`: list of tile names (strings) or tile ids (non-negative integers). On symmetry-expanded
  socket models, a base tile name selects all of its rotated/mirrored variants; a variant name such
  as `"road@r1"` selects only that variant.
- `tags`: list of tag names resolved from `tile_tags` (`{ "<tag>": ["name" | id] }`) and, on
  `procgen.wfc_solve`, optional inline `tiles[].tags`.
- `sockets`: list of socket labels (strings). Selects every tile that carries a matching label on
  at least one side. For `path` constraints, a `sockets`-only selector defaults to directional
  exit connectivity (`edged: true`), so two neighboring cells connect only when their shared edge
  carries a matching path socket on both tiles.

## Examples

### Inline tiled solve (`procgen.wfc_solve`) with border, path and count

```json
{"method":"procgen.wfc_solve","params":{"size":[7,7],"seed":3,"tiles":[{"name":"grass","weight":5},{"name":"road","weight":1.5,"tags":["walkable"]},{"name":"wall","weight":2,"tags":["edge"]}],"border":[{"tags":["edge"]}],"path":[{"tags":["walkable"],"endpoints":[[1,1],[5,5]]}],"count":[{"tags":["walkable"],"min":9,"max":18}]}}
```

### Versioned socket tile set (`procgen.wfc_generate`) with socket path, tag border and count

```json
{"method":"procgen.wfc_generate","params":{"rules":{"format_version":1,"dimensions":2,"match_mode":"same","tiles":[{"name":"grass","weight":4,"sockets":{"east":"0","south":"0","west":"0","north":"0"}},{"name":"road_ew","weight":2,"sockets":{"east":"1","south":"0","west":"1","north":"0"}},{"name":"road_ns","weight":2,"sockets":{"east":"0","south":"1","west":"0","north":"1"}},{"name":"turn_es","weight":1.5,"sockets":{"east":"1","south":"1","west":"0","north":"0"}},{"name":"turn_sw","weight":1.5,"sockets":{"east":"0","south":"1","west":"1","north":"0"}},{"name":"turn_wn","weight":1.5,"sockets":{"east":"0","south":"0","west":"1","north":"1"}},{"name":"turn_ne","weight":1.5,"sockets":{"east":"1","south":"0","west":"0","north":"1"}},{"name":"cross","weight":1,"sockets":{"east":"1","south":"1","west":"1","north":"1"}},{"name":"cap_e","weight":0.6,"sockets":{"east":"1","south":"0","west":"0","north":"0"}},{"name":"cap_s","weight":0.6,"sockets":{"east":"0","south":"1","west":"0","north":"0"}},{"name":"cap_w","weight":0.6,"sockets":{"east":"0","south":"0","west":"1","north":"0"}},{"name":"cap_n","weight":0.6,"sockets":{"east":"0","south":"0","west":"0","north":"1"}}],"connections":[]},"size":[7,7],"seed":5,"tile_tags":{"open":["grass"]},"border":[{"tags":["open"]}],"path":[{"sockets":["1"],"endpoints":[[1,1],[5,5]]}],"count":[{"sockets":["1"],"min":9,"max":25}]}}
```

## Parameters

### `border` (array, optional)

Each entry is `{ tiles?, tags?, sockets?, sides?, exclude_sides?, invert_area?, ban? }`:

- `sides`: optional array of face names from `west` (`x_min`), `east` (`x_max`), `north` (`y_min`),
  `south` (`y_max`), `down` (`z_min`), `up` (`z_max`), `all_2d`, `all_3d` (`all`). When omitted,
  selects the four perimeter edges on a 2D grid (`depth == 1`) or all six outer faces on a 3D grid.
- `exclude_sides`: optional array of face names subtracted from `sides`.
- `invert_area`: boolean (default `false`); applies to the interior complement when `true`.
- `ban`: boolean (default `false`); forbids the selected tiles on matching cells instead of
  restricting those cells to the selected tiles.

### `count` (array, optional)

Each entry is `{ tiles?, tags?, sockets?, min?, max?, eager? }`:

- `min` / `max`: non-negative inclusive bounds on the total number of cells holding any tile in
  the selected set. At least one of `min` or `max` is required; `min <= max`.
- `eager`: boolean (default `false`); eagerly places or bans matching cells at initialization.

### `path` (array, optional)

Each entry is `{ tiles?, tags?, sockets?, endpoints?, single_component?, edged?, use_pick_heuristic? }`:

- `endpoints`: optional list of `[x, y]` or `[x, y, z]` coordinates that must all lie in one
  connected region of path tiles. When omitted or empty, every placed path tile must form a single
  connected component.
- `single_component`: boolean (default `false` when `endpoints` is non-empty; `true` when empty).
- `edged`: boolean (default `true` when selected solely by `sockets`, `false` otherwise). Uses
  directional socket exits instead of cell adjacency. `edged: true` without a `sockets` selector
  is `wfc_invalid_model` (the call does not fall back to cell adjacency).
- `use_pick_heuristic`: boolean (default `true`); prioritizes undecided cells along the growing
  path frontier until endpoints are connected.

### Retry budgets

- `max_restarts`: integer `0..=1000` (default `16`). Each restart derives a deterministic seed.
- `block_repair_attempts`: integer `0..=64` (default `8`). Bounded sub-block modification fallback
  when restarts exhaust their budget.

## Errors

Constrained calls report `F0002` with `data.reason`:

| `data.reason` | Meaning |
|---|---|
| `wfc_bad_params` | Malformed constraint JSON, unknown side name, missing `min`/`max`, or limit exceeded |
| `wfc_invalid_model` | Unknown tile/tag name, empty selector, `min > max`, out-of-range endpoint, or bad model |
| `wfc_unsatisfiable` | Proven contradictory: no grid satisfies the model and constraints |
| `wfc_gave_up` | Exhausted the bounded backtrack and restart budget without finding a solution |

Unconstrained calls (none of `border`, `count`, `path` supplied) keep `wfc_contradiction` and
`wfc_backtrack_limit` unchanged.

## Rust library and `wfc.solve` node

- Library: `regia_procgen::wfc_constraints` (`GlobalConstraints`, `BorderConstraint`,
  `BorderSides`, `CountConstraint`, `PathConstraint`, `PathConnectivity`, `TileTagMap`,
  `solve_constrained`, `solve_constrained_with_stats`, `verify_global_constraints`) and
  `regia_procgen::wfc_tileset::generate_constrained`.
- Procedural graph node `wfc.solve`: optional settings `tile_tags`, `border_constraints`,
  `count_constraints`, `path_constraints`, `max_restarts`, `block_repair_attempts`, plus optional
  `tags` on inline `tiles` records.
