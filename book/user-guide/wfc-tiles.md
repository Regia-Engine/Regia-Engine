# WFC tile sets

A tile set is a list of named tiles. Each tile has a weight and a socket label on each side.
Wave function collapse fills a 2D or 3D grid so that every pair of tiles that share an edge has
labels that are allowed to meet. The same seed, the same set and the same pins always produce
the same grid.

Save the set as `.wfctiles.ron` (`wfc-tileset`, version 1). A file with no version is version 0:
tiles carry `edge: [east, south, west, north]`, the set is 2D, and `regia upgrade-project`
rewrites it as version 1.

```text
(
    format_version: 1,
    dimensions: 2,
    match_mode: "same",
    tiles: [
        (name: "grass", weight: 6.0, sockets: (east: "0", south: "0", west: "0", north: "0")),
        (name: "road_ew", weight: 1.0, sockets: (east: "1", south: "0", west: "1", north: "0")),
        (name: "road_ns", weight: 1.0, sockets: (east: "0", south: "1", west: "0", north: "1")),
        (name: "cross", weight: 1.0, sockets: (east: "1", south: "1", west: "1", north: "1")),
    ],
    connections: [],
)
```

Socket order is east, south, west, north, then up and down. `y` grows south. Write each
orientation as its own tile (`road_ew` and `road_ns` above). An empty `up` or `down` label
leaves that vertical side free.

`match_mode` `"same"` lets two facing labels meet when they are equal. A non-empty
`connections` list replaces that rule: only listed pairs meet, in either order. `"edge"` uses
Wang matching (a label meets the reverse of the facing label) and also allows every pair in
`connections`.

To keep geometry that is already in the level, pass those cells as occupancy pinned to one
solid tile. Pass author pins in `fixed`. An author pin on the same cell replaces the occupancy
pin.

Agents call `procgen.wfc_generate`. The parameters, the returned stats and the error reasons
are in [WFC tile sets](../agents/wfc-tiles.md).

## Global constraints (border, count and path)

Path, border and count constraints are passed on the solve request rather than stored in
`.wfctiles.ron` (the v1 format stays unchanged):

- **Border:** restrict outer boundary faces (or the inverted interior) to a tile, tag or socket
  set, or ban a tile set from them (`BorderConstraint`, `BorderSides`).
- **Count:** keep the total count of a tile or tag group within `[min, max]` (`CountConstraint`).
- **Path:** require chosen tiles (by tag, tile list or socket label) to connect given endpoints
  (or form a single connected region). Selecting by socket uses directional exit connectivity so
  adjacent tiles only link across edges carrying matching path sockets (`PathConstraint`,
  `tiles_and_exits_for_sockets`).

```rust
# fn example() -> Result<(), Box<dyn std::error::Error>> {
use regia::procgen::wfc::GridSize;
use regia::procgen::wfc_constraints::{
    BorderConstraint, CountConstraint, GlobalConstraints, PathConstraint,
    tiles_and_exits_for_sockets,
};
use regia::procgen::wfc_tileset::{
    WfcGenerateRequest, WfcSocketLink, WfcSockets, WfcTileRecord, WfcTileSetFile,
    generate_constrained,
};
# let tile = |name: &str, e: &str, s: &str, w: &str, n: &str| WfcTileRecord {
#     name: name.to_string(),
#     weight: 1.0,
#     sockets: WfcSockets::horizontal(e, s, w, n),
# };
# let mut tileset = WfcTileSetFile::new(2, vec![
#     tile("grass", "0", "0", "0", "0"),
#     tile("road", "1", "1", "1", "1"),
# ]);
# tileset.connections.push(WfcSocketLink { a: "0".into(), b: "0".into() });
# tileset.connections.push(WfcSocketLink { a: "1".into(), b: "1".into() });
# tileset.connections.push(WfcSocketLink { a: "0".into(), b: "1".into() });
# let request = WfcGenerateRequest {
#     tileset: &tileset,
#     size: GridSize::new_2d(5, 5),
#     seed: 1,
#     fixed: &[],
#     periodic: false,
#     max_backtracks: 1_000,
#     occupancy: None,
# };
let (road_tiles, exits) = tiles_and_exits_for_sockets(&tileset, &["1"]);
let global = GlobalConstraints::new()
    .with_border(BorderConstraint::allow(vec![0]))
    .with_path(PathConstraint::between(road_tiles.clone(), vec![[1, 1, 0], [3, 3, 0]]).with_exits(exits))
    .with_count(CountConstraint::range(road_tiles, 5, 9));
let (result, _stats) = generate_constrained(&request, &global)?;
# assert!(result.stats.rules_ok);
# Ok(())
# }
```

See [WFC global constraints](../agents/wfc-constraints.md) for JSON examples on `procgen.wfc_solve`
and `procgen.wfc_generate`, and `wfc.solve` node settings.
