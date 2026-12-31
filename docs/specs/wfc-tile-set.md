# Socket tile set (`wfc-tileset`)

File suffix `.wfctiles.ron`. Current version: 1. Registry name: `wfc-tileset`.

## Version 1

A RON struct. Unknown fields are refused.

- `format_version`: `1`.
- `dimensions`: `2` or `3`.
- `match_mode`: `"same"` or `"edge"`. Omitted means `"same"`.
- `tiles`: one or more records, in tile-id order. The first record is id 0.
  - `name`: non-empty, unique in the file.
  - `weight`: finite and greater than 0. Omitted means `1.0`.
  - `sockets`: `east`, `south`, `west`, `north`, `up`, `down`. Omitted labels are empty strings.
- `connections`: optional `{ a, b }` pairs. Omitted means an empty list.

Empty `up` or `down` leaves that vertical side unconstrained. A 2D set (`dimensions: 2`) may
only be solved on a grid whose depth is 1. A 3D set may be solved on a depth-1 grid; the
vertical rules are then unused.

`"same"` with an empty connection list: facing labels meet when they are equal, including two
empty labels. A non-empty list replaces that rule. `"edge"`: a label meets the character-reverse
of the facing label, and any listed pair also meets.

The file does not turn tiles. Each orientation is its own record.

The wire fingerprint is the serde field names of the file, one tile, its sockets and one
connection, joined by `;` between types and `,` inside a type. The recorded BLAKE3 is
`WFC_TILESET_SCHEMA_HASH` in `regia_procgen::wfc_tileset`.

## Version 0

A versionless file, or `format_version: 0`. Tiles carry `edge: [east, south, west, north]`
instead of `sockets`. The set is two-dimensional, `"same"` matching, unconstrained vertical
sockets and no connection list. `migrate_wfc_tileset` writes canonical version 1.
`wfc_tileset_file_version` reports `Some(0)` when the version field is missing. Empty bytes
are an error (`wfc-tileset: empty file`).

## Solve

`generate` compiles the file with `TiledModel::with_adjacency` and runs the seeded solver.
Optional pins (`fixed`) and level occupancy are applied before the search. Occupancy is applied
first; a `fixed` pin on the same cell replaces it. Success returns the grid, one name per cell
and counters (`seed`, `cells`, `backtracks`, `constrained_cells`, `distinct_tiles`, `rules_ok`).
`rules_ok` is `WfcGrid::validate`. `Contradiction` and `BacktrackLimit` return no grid.

Version 1 is part of [format batch 4](12-assets.md). A second project upgrade
leaves files already at version 1 unchanged.

## Global constraints on solve (ADR-15977)

`.wfctiles.ron` v1 is unchanged. Global **border**, **count** and **path** constraints and an
optional solve-request `tile_tags` map are passed alongside `WfcGenerateRequest` via
`regia_procgen::wfc_tileset::generate_constrained` (and via optional `tile_tags`, `border`,
`count`, `path`, `max_restarts`, `block_repair_attempts` fields on `procgen.wfc_generate`).
Socket selectors resolve directly from `WfcTileRecord::sockets` (`tiles_and_exits_for_sockets`),
enabling directional exit path connectivity without adding fields to the tile-set file.
