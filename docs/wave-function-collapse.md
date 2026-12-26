# Wave Function Collapse (`regia_procgen::wfc`)

Wave Function Collapse (Gumin 2016) fills a grid one cell at a time. Each cell
starts out able to hold any tile (or pattern); repeatedly, the solver picks
the undecided cell of lowest Shannon entropy, collapses it to one tile chosen
in proportion to the tile weights, and propagates: any tile that no longer
has a compatible neighbor left in some adjacent cell is deleted there,
cascading as far as the constraints reach. The result is a grid in which
every adjacent pair satisfies the model's adjacency rules.

This implementation adds bounded chronological backtracking on top of the
classic loop: collapses are decisions on a stack, every propagation change is
recorded on an undo trail, and a contradiction unwinds to the newest decision
and forbids its choice there, instead of discarding the whole grid.

## The two models

**Tiled model.** Declare tiles (`TileDef`, with optional weights) and
adjacency rules (`AdjacencyRule`): for each tile and each of the six
`Direction`s (east/west/south/north/up/down), which tiles may sit on that
side. A side with no rule allows every tile. `TiledModel::with_adjacency`
builds the same thing from a predicate, which suits edge-socket tilesets.

```rust
use regia_procgen::wfc::{AdjacencyRule, Direction, TileDef, TiledModel};

let model = TiledModel::new(
    vec![TileDef::with_weight("grass", 6.0), TileDef::new("water")],
    vec![
        // Grass may touch anything; water may only touch water going east.
        AdjacencyRule::new(1, Direction::East, vec![1]),
    ],
)?;
```

**Overlapping model.** Give a `SampleGrid` of `u32` symbols and a pattern
size `N`. Every `N`×`N` (or `N`×`N`×`N` in 3D) block in the sample becomes a
pattern weighted by its frequency; patterns may sit next to each other only
when they agree on their overlap, so every `N`-block of the output occurs in
the sample. `OverlappingModel::from_sample` treats the sample as periodic
when extracting blocks; `from_sample_with` also supports non-wrapping
extraction. The output `WfcGrid::tiles()` holds pattern ids and
`WfcGrid::values()` holds the reconstructed symbols, directly comparable to
the sample.

## Solving

```rust
use regia_procgen::wfc::{
    solve, Boundary, CellConstraints, GridSize, WfcModel, WfcOptions,
};

let size = GridSize::new_2d(32, 32);
// Every border cell must be tile 0 ("wall", say).
let constraints = CellConstraints::with_border_2d(size, &[0]);
let opts = WfcOptions::default()
    .with_boundary(Boundary::Fixed)
    .with_max_backtracks(10_000);
let grid = solve(&WfcModel::Tiled(model), size, &constraints, 42, &opts)?;
```

`WfcSpec` bundles the same five arguments as one value, and each model type
(and `WfcModel`) has a matching `solve` method. Two or three dimensions are
just the `depth` of `GridSize` (`1` = 2D); an overlapping model built from a
2D sample refuses a 3D size and vice versa.

- **Boundary.** `Boundary::Fixed` leaves edge cells unconstrained on their
  outer side; `Boundary::Periodic` wraps every axis, producing tileable
  output whose wrapping edges are valid too.
- **Weights.** Tile weights and pattern frequencies bias both the entropy
  ordering and the weighted choice at each collapse.
- **Constraints.** `CellConstraints::force*` pins individual cells to a
  subset of tiles before solving (and propagation does the rest).
- **Determinism.** All randomness comes from `regia_core::math::Rng` seeded
  with the caller's `seed`; the same input always produces the same grid.

Agents run the same solver through `procgen.wfc_solve` (inline tileset or sample, at most
65 536 cells); see `book/agents/procgen.md` § Wave Function Collapse.

## Failures

`solve` never panics on bad input; it returns `WfcError`:

| Variant | Meaning |
|---|---|
| `InvalidModel` | Malformed input: empty tileset, NaN/non-positive weight, zero or oversized grid, out-of-range rule or constraint, `N` larger than the sample, dimension mismatch |
| `Contradiction` | The model plus constraints admit no valid grid (the search was exhausted) |
| `BacktrackLimit` | A contradiction was reached after the `max_backtracks` budget ran out; raise the budget or relax the model |

Use `max_backtracks` to keep generation inside a frame budget: a small budget
fails fast on hostile tilesets at the price of occasionally rejecting a
solvable request.

## Provenance

The algorithm is derived from Maxim Gumin, "Wave Function Collapse
Algorithm" (2016), with support-count arc consistency (AC-4, Mohr &
Henderson 1986) as the propagation mechanism; see the entry at the end of `docs/provenance.md`. The
code in `crates/regia_procgen/src/wfc.rs` is original; do not add derivative
code from any other WFC implementation (cleanroom rules, `docs/01-cleanroom.md`).

## Tile set asset

`regia_procgen::wfc_tileset` stores a socket tile set as `.wfctiles.ron` (`wfc-tileset` v1).
Each tile is a name, a positive weight and a label on each side. `generate` compiles that
table with `TiledModel::with_adjacency` and calls `solve_with_stats`. The grid, the per-cell
names and the counters (`backtracks`, pinned cells, distinct tiles, `rules_ok`) come back
together. `rules_ok` is `WfcGrid::validate`.

A 2D set refuses a grid whose depth is not 1. Empty vertical labels leave that side
unconstrained. `match_mode` `"same"` joins equal labels, unless `connections` is non-empty, in
which case only listed pairs meet. `"edge"` joins a label to the reverse of the facing label
and also joins listed pairs. The file does not rotate tiles: each orientation is its own record.

`fixed` pins named cells before the search. `occupancy` pins cells already filled by level
geometry to one solid tile, and a `fixed` pin on the same cell replaces it. A contradiction
or a spent `max_backtracks` budget returns `WfcTilesetError` and no partial grid.

Version 0 is a versionless file with `tiles[].edge: [east, south, west, north]`.
`migrate_wfc_tileset` writes version 1. Agents call `procgen.wfc_generate` (at most 65 536
cells). See `book/agents/wfc-tiles.md` and `docs/specs/wfc-tile-set.md`.

```text
generate(rules, size, seed) -> grid + names + stats
```

## Global constraints (`regia_procgen::wfc_constraints`, ADR-15977)

`regia_procgen::wfc_constraints` adds three solve-request constraints on top of the AC-4 solver
without changing `.wfctiles.ron` v1:

- **Border (`BorderConstraint`):** restricts or bans a tile subset on selected outer faces
  (`BorderSides::ALL_2D` in 2D, `BorderSides::ALL_3D` in 3D by default, with optional
  `exclude_sides`, `invert_area` and `ban`). Applied during initialization, intersecting cleanly
  with per-cell `CellConstraints`.
- **Count (`CountConstraint`):** bounds the total occurrence count of a tile or tag set inside
  `[min, max]` (with optional `eager` initialization). Tracks per-cell `Yes`/`Maybe`/`No`
  quadstates incrementally on the solver undo trail, banning remaining candidates at `max` and
  forcing them at `min`.
- **Path (`PathConstraint`):** keeps chosen path tiles (by tile id, tag or socket label) forming a
  connected region linking all `endpoints` (or a single connected component when `endpoints` is
  empty or `single_component` is true). Supports cell adjacency (`PathConnectivity::AdjacentTiles`)
  and directional socket-exit graphs (`PathConnectivity::TileExits`). Runs iterative Tarjan
  articulation-point propagation, forcing cut-vertices onto the path and guiding collapse order
  along the growing path frontier (`use_pick_heuristic`).

`solve_constrained` / `solve_constrained_with_stats` / `solve_constrained_cancellable` and
`wfc_tileset::generate_constrained` propagate global constraints in a fixed-point loop with AC-4,
chronological backtracking, deterministic SplitMix64 restarts (`max_restarts`, default 16) and a
bounded sub-block modification fallback (`regia_procgen::wfc_block_repair`, default 8 attempts).
Failures return `WfcConstraintError::{InvalidModel, Unsatisfiable, GaveUp, Cancelled}` instead of
hanging.

The same constraints are available on `wfc.solve` (`tile_tags`, `border_constraints`,
`count_constraints`, `path_constraints`, `max_restarts`, `block_repair_attempts`) and on
`procgen.wfc_solve` and `procgen.wfc_generate` (`tile_tags`, `border`, `count`, `path`,
`max_restarts`, `block_repair_attempts`); see `book/agents/wfc-constraints.md`.

Ported constraint propagation from BorisTheBrave/DeBroglie (MIT) and sub-block modification from
merrell42/model-synthesis (MIT, C++ files outside `third_party/`); see `docs/ported-sources.toml`
and `docs/provenance.md`.
