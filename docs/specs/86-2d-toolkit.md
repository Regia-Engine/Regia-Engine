# 86 — 2D toolkit remainder: auto-tiling rules and the 2D editor mode

Status: proposed (ADR-1889; §§ 14–22 proposed by ADR-15277). Version line: v0.4.0 "content creation"
(`docs/versions.md`) for §§ 1–13, which are built; v0.9.4 "Getting started + 2D" for §§ 14–22, which complete
the 2D story (2D project mode, 2D lights, the editor's 2D scene view, planar physics, pixel-art rules and the
2D templates). Plan row "2D toolkit remainder (auto-tiling, 2D editor mode)" (`docs/master-plan.md`). Parent:
`docs/specs/22-tier2.md` § T2.10, whose 2026-10-08 implementation left three items open: auto-tiling
rules and the 2D editor mode (built, §§ 2–13) and 2D lights (unparked by ADR-15277, § 16).

## 1. Purpose

A level designer paints a terrain ("grass", "water", "wall") onto a tile layer and the right edge,
corner and inner tiles appear by themselves; erasing a cell repairs its neighbours. The same
operation is available to code, to the agent protocol and to the editor, and it always produces the
same tiles for the same input. The editor gets a 2D mode: an orthographic view onto the map's
plane that shows the map's tiles, a tile grid, a hover cell, a 2D tab with a tile palette, and a
tile/terrain brush whose strokes are undoable and can be saved back to the `.tilemap.ron`.

The output of auto-tiling is an ordinary tile layer. Nothing about drawing, collision or the frozen
`.tilemap.ron` shape changes (it was v1 then; v2 since ADR-2597 adds the orientations of § 12): the rules are an authoring tool, applied when a cell is painted (by
the editor, an agent, or game code that builds levels at run time).

## 2. Model

- A **rule set** (`.autotile.ron`) is bound to one tileset of a map, by tileset name.
- A rule set holds one or more **terrains**. Each terrain owns a set of **member tiles** (local ids
  in that tileset): every tile its rules can output, its variants, and an optional extra `members`
  list. A cell belongs to terrain *T* when its tile is from the bound tileset and its local id is a
  member of *T* (flip bits are ignored). Member sets of the terrains of one rule set are disjoint.
- **Resolving** a cell that belongs to *T*: look at its 8 neighbours (row 0 is the top row, so north
  is `y − 1`; on staggered and hexagonal maps these are the geometric neighbors of § 13), compute which of them also belong to *T*, and pick the output tile from the terrain's
  **layout**. Cells off the map count as *T* when `border: Same` (the default; a terrain runs off the
  edge without an edge tile) and as not-*T* with `border: Empty`.
- **Painting** terrain *T* (or erasing) over a list of cells writes a member of *T* (or `0`) into
  every painted cell, then resolves every cell of any terrain in the painted cells and their
  8-neighbourhood. Because resolution reads only membership and every output is a member of the same
  terrain, the result does not depend on the order of cells or of strokes that set the same
  membership: painting A then B gives the same layer as B then A, and as re-resolving the whole
  layer afterwards. Where two strokes with different brushes (two terrains, or a terrain and erase)
  cover the same cell, the later stroke's brush sets that cell's membership (ADR-5817).

### 2.1 Layouts

| Layout | Mask | Tiles | Use |
|---|---|---|---|
| `Edge16([t; 16])` | 4 bits, N = 1, E = 2, S = 4, W = 8 | index = mask | Walls, pipes, simple coasts ("marching squares"-style edge set) |
| `Blob47([t; 47])` | 8 bits clockwise from north: N = 1, NE = 2, E = 4, SE = 8, S = 16, SW = 32, W = 64, NW = 128; a corner bit counts only when both edges next to it are set | index = position of the reduced mask among the 47 reduced masks in ascending order (0 → 0, 1 → 1, 4 → 2, 5 → 3, 7 → 4, …, 255 → 46) | Ground, water, any terrain with inner corners |
| `Rules([rule, …])` | 3×3 pattern | first matching rule wins; `fallback` (or the first rule's tile) when none matches | Anything the presets do not cover |

A pattern rule's `pattern` is nine cells, row by row, top row first (whitespace and `/` are ignored so
it can be written `"?#? / ### / ?.?"`): `#` = the neighbour belongs to this terrain, `.` = it does not,
`?` = either. The centre cell must be `#` or `?`. An output can carry flips (`flip_x`, `flip_y`,
`diagonal`, the GID flag bits of `.tilemap.ron`).

### 2.2 Variants

`variants: { 12: [(tile: 12, weight: 6), (tile: 40, weight: 1), (tile: 41, weight: 1)] }` replaces a
resolved tile with a weighted pick. The pick is a pure function of `(seed, x, y, base tile)`
(`mix64(mix64(seed << 32 | tile) ^ (x << 32 | y))` with `mix64` SplitMix64's output step, golden
gamma added and then the finalizer; then `hash % total_weight`; `variant_hash`, ADR-5817), so the same cell always shows
the same variant whatever the paint order, on every platform.

## 3. Rust API (`regia_2d::autotile`)

```rust
pub const AUTOTILE_FORMAT_VERSION: u32 = 2;   // v2: WangCorner (ADR-2597)

pub struct AutoTileSet {            // the `.autotile.ron` document
    pub version: u32,
    pub tileset: String,            // tileset name in the map
    pub seed: u32,                  // default 0
    pub border: Border,             // Same (default) | Empty
    pub terrains: Vec<Terrain>,
}
pub struct Terrain {
    pub name: String,
    pub layout: Layout,             // Edge16(Vec<u32>) | Blob47(Vec<u32>) | Rules(Vec<PatternRule>) | WangCorner(Vec<u32>) (§ 12)
    pub fallback: Option<u32>,      // Rules only
    pub members: Vec<u32>,          // extra member tiles
    pub variants: BTreeMap<u32, Vec<WeightedTile>>,
}
pub struct PatternRule { pub pattern: String, pub tile: u32, pub flip_x: bool, pub flip_y: bool, pub diagonal: bool }
pub struct WeightedTile { pub tile: u32, pub weight: u32, pub flip_x: bool, pub flip_y: bool, pub diagonal: bool }

impl AutoTileSet {
    pub fn from_ron(text: &str) -> Result<Self, AutoTileError>;   // version gate, migrate, validate
    pub fn to_ron(&self) -> Result<String, AutoTileError>;
    pub fn validate(&self) -> Result<(), AutoTileError>;
    pub fn terrain_index(&self, name: &str) -> Option<usize>;
    pub fn bind(&self, map: &TileMapAsset) -> Result<BoundAutoTiles<'_>, AutoTileError>;
}
impl BoundAutoTiles<'_> {
    pub fn terrain_at(&self, map: &TileMapAsset, layer: usize, x: u32, y: u32) -> Option<usize>;
    pub fn resolve(&self, map: &TileMapAsset, layer: usize, x: u32, y: u32) -> Option<u32>; // raw GID
    pub fn paint(&self, map: &mut TileMapAsset, layer: usize, brush: TerrainBrush, cells: &[(u32, u32)])
        -> Result<Vec<TileChange>, AutoTileError>;                 // TerrainBrush::Terrain(i) | Erase
    pub fn apply_layer(&self, map: &mut TileMapAsset, layer: usize) -> Result<Vec<TileChange>, AutoTileError>;
}
pub struct TileChange { pub x: u32, pub y: u32, pub before: u32, pub after: u32 }
pub fn blob47_index(mask: u8) -> usize;  pub const fn edge16_mask(north: bool, east: bool, south: bool, west: bool) -> usize;  // exposed for tools and tests
pub fn autotile_schema_fingerprint() -> String;  pub fn autotile_migration_sources() -> Vec<u32>;
```

`TileChange` lists only cells whose raw GID changed, sorted by `(y, x)`; applying `before` values in
reverse restores the layer bit for bit (the editor's undo uses it).

Run time: `regia_2d::AutoTiles` (a resource: rule sets by name, `insert`, `get`; `Sprite2dPlugin`
adds it) and the existing `SpriteAssets::tilemap_mut(path)` (copy-on-write: tileset images stay
shared, `revision` bumps, the sprite pass draws the new tiles the next frame). In-memory edits are
lost on a hot reload of the map's source, as any runtime edit of a loaded asset.

## 4. Format: `.autotile.ron` (v1, now v2)

Frozen from this ADR on (`specs/12` § 4a): `format_version` is the `version` field (1 at first; 2
since ADR-2597, which added `WangCorner`). A newer version is refused before the body is parsed; the
migration chain has one step, `VersionStep { from: 1, .. }` (a v1 file is a valid v2 file), and
`regia upgrade-project` rewrites the version number. `cargo xtask
check-formats` hashes the shape (`autotile_schema_fingerprint`); `regia upgrade-project` lists the
format. Reference: `docs/formats/autotile-ron.md`, example `docs/formats/autotile.example.ron`.

Limits (validated): ≤ 256 terrains, ≤ 1024 rules per terrain, ≤ 64 variants per tile, weights 1 ..=
65 535, names ≤ 256 bytes, ≤ 65 536 extra `members` or variant keys per terrain, unique terrain names, disjoint member sets, layouts of exactly 16 / 47
entries. `bind` checks that the tileset exists in the map and that every tile id is `< tile_count`.

**Cook.** `.autotile.ron` is an authoring file: the editor reads it from the project, games that
paint at run time embed it (`include_str!` + `AutoTileSet::from_ron`) or ship it as a plain file.
A cooked form is out of scope for v1 (§ 9).

## 5. Agent-protocol surface

Runtime methods (`regia_agent`, `book/agents/2d.md`, Permission `EditScene`, mutating; the two that only read,
`tilemap.autotile_list` and `tilemap.stamp_copy` (§ 12), are `Read` and non-mutating, ADR-5817):

| Method | Params | Result |
|---|---|---|
| `tilemap.set_tile` | `entity?`, `layer`, `x`, `y`, `gid` (0 = erase), `flip? {x,y,diagonal}` | `{ cell, layer, before, after }` |
| `tilemap.autotile_list` | — | `{ rule_sets: [{ name, tileset, border, seed, terrains: [{ name, layout, rules, members, variants }] }] }` |
| `tilemap.autotile_register` | `name`, `ron` (`.autotile.ron` text, ≤ 1 MiB; longer is refused by the method contract with `F0002`) **or** `path` (cooked, § 12) | `{ name, terrains, replaced, path? }` |
| `tilemap.paint` | `entity?`, `layer`, `rules`, `terrain` **or** `erase: true`, `cells: [[x, y], …]` **or** `rect: [x0, y0, x1, y1]` | `{ count, truncated, changed: [{ cell, before, after }] }` (at most 1 000 listed) |
| `tilemap.autotile` | `entity?`, `layer`, `rules` | `{ changed: count }` (re-resolves every terrain cell of the layer) |

Errors carry `data.code` (with the JSON-RPC code `-32602`, or `-32001` for `tile_unknown_rules`), one of `tile_bad_params`,
`tile_not_tile_layer`, `tile_outside_map`, `tile_bad_gid`, `tile_unknown_rules`,
`tile_unknown_terrain`, `tile_bind_failed` (also a layer whose data is not `width × height` long), `tile_bad_rules`, `tile_too_many_cells` (≤ 65 536 cells a call). All are
listed with their meaning in the book page.

Editor methods (`regia_editor`, `book/agents/editor-2d.md`):

| Method | Params | Result |
|---|---|---|
| `editor.mode2d_get` | — | `{ active, map, rules, layer, brush, grid, hover, origin, view, clock, undo_depth }`; `clock` is `{ playing, time_ms }` (§ 13); `map.tilesets` lists `name`, `first_gid`, `tile_count`, `columns`, `image`, `loaded`, `error`; `view` is `{ tiles, stride }` of the front pane's last frame |
| `editor.mode2d_set` | `active?`, `map?` (path of a `.tilemap.ron`), `discard?`, `layer?`, `rules?` (path of an `.autotile.ron`, `null` clears), `brush?` (`{tile: gid, flip?}` / `{terrain: name}` / `{erase: true}`), `grid?`, `clock?` (`{ play?, reset?, step_ms? }`, § 13), `reload_images?`, `origin?` | the new state |
| `editor.tile_stroke` | `cells: [[x, y], …]` | `{ changed, undo_depth }`: one undo entry for the whole stroke |
| `editor.tilemap_save` | `path?` | `{ path, bytes }`: atomic write of the edited `.tilemap.ron` |

The editor's undo stack (`editor.undo` / `editor.redo`) undoes and redoes strokes exactly. Editor
errors are `F0002` with `data.mode2d_error` (the editor-extension convention): `mode2d_bad_params`,
`mode2d_no_map`, `mode2d_no_rules`, `mode2d_unknown_terrain`, `mode2d_bad_layer`,
`mode2d_outside_map`, `mode2d_bad_gid`, `mode2d_not_tilemap_ron`, `mode2d_load_failed`,
`mode2d_bad_rules`, `mode2d_save_failed`, `mode2d_unsaved`.

## 6. Editor 2D mode

`regia_editor::mode2d`. Turning the mode on loads the map document from its `.tilemap.ron` (and the
rule set, when named), switches the focused viewport to the front orthographic view (looking down
−Z: +X right, +Y up, the 2D world plane), and frames the map. With the mode on, left-drag paints with
the brush (tile, terrain, erase), right-drag pans and the wheel zooms as in any ortho pane; a stroke
(press → release) is **one** undo entry, on the layer it started on; a fast drag paints every cell on
the line between two pointer samples (Bresenham). The viewport draws the document's tiles, then the
map bounds, the tile grid (when a tile is at least 4 px on screen), the hover cell and a
half-transparent preview of the tile brush. Hotkeys with the viewport focused: `B` toggles the
mode; with it on, Shift held while painting erases (`E` stays the rotate gizmo), `,` / `.`
previous / next layer, `[` / `]` previous / next terrain. Saving is `editor.tilemap_save`; saving
the level (File → Save level, Save level as…, the save on close, `editor.save_level`) also writes
the map when it has unsaved edits (`tilemap_saved` in the `editor.save_level` answer). Only
`.tilemap.ron` sources load: Tiled sources (`.tmx`, `.tmj`) are edited in Tiled. Loading another map over unsaved edits needs `discard: true`.

**The 2D tab** (`mode2d::panel`, `Panel::Mode2d`, titled "2D"; `B` focuses it when no map is loaded)
draws the state the agent methods change: the mode and grid switches, Open map…, Save map, Reload
images, Open rules…, Clear rules, the tile layers, Erase, the terrains, the flip switches and a palette
of the tileset's tiles. Opening a map over unsaved edits asks: Save and open, Discard and open, or
Cancel.

**Tile images** (`mode2d::tiles`). The sprite pass renders into the game's frame, not into the editor
pane, so the pane draws the document itself with textured egui meshes, one per layer and tileset,
over the 3D frame. Each tileset's image is decoded once on load (`image`, relative to the map file)
and uploaded with nearest filtering. Placement and texture coordinates are those of the sprite pass
(`sprite2d.wgsl`): flip bits, layer offset, layer opacity, tiles larger than the grid anchored at the
cell's bottom-left. Animated tiles show the frame of the pane's clock (§ 13): a paused clock at 0 shows the first
animation frame, which can differ from the cell's base tile. An image that is missing, broken or larger
than the GPU's texture limit is reported in `map.tilesets[].error`, and its tiles draw in flat colors
per tile id, so painting still works. An image changed on disk comes back with Reload images
(`reload_images`).

## 7. Determinism

Resolution and variant picks are integer-only functions of membership, positions and the seed; no
floating point, no hash-map iteration order, no clock. `paint` and `apply_layer` produce identical
layers on Linux, Windows, Android aarch64 and macOS. Tests pin exact output layers.

## 8. Tests and acceptance

1. `blob47_index`: exactly 47 reduced masks, 0 → 0, 255 → 46, reduction drops lone corners.
2. Edge16 and Blob47 over hand-checked maps (a 3×3 block, a ring, a single cell, a line) give the
   pinned tile ids; `border: Empty` adds edges at the map boundary.
3. Pattern rules: first match wins, `?` / `.` / `#` semantics, fallback, flips land in the GID bits.
4. Order independence: random stroke orders (fixed seeds) give byte-identical layers, equal to
   `apply_layer` on the final membership.
5. Erase repairs the neighbours; `TileChange` before-values restore the layer exactly.
6. Variants: the pick depends on `(seed, x, y)` only, the distribution follows the weights over a
   large region within a fixed tolerance (counted, not timed).
7. Format: RON round trip; newer version refused; validation errors (layout size, overlapping members,
   duplicate names, bad pattern, zero weight, limits); `bind` errors (unknown tileset, id out of range);
   the published example parses.
8. Agent: each method's success path and each `tile_*` error code (unit tests on a `World`); contract
   rows and coverage calls.
9. Editor: stroke → one undo entry, undo/redo restore the layer; save writes a file that parses back
   equal; cursor → cell through the front view's matrix lands on the right cell; a layer change
   during a drag leaves the stroke on its layer.
10. Tile images: corner UVs for every flip against pinned values; a quad's corners equal the
    `project` of its cell, and the pick under its centre is that cell; culling, hidden and transparent
    layers, opacity, layer offset, oversized tiles; a 1024 × 1024 layer stays inside the quad budget;
    a missing or broken image is reported, not fatal. End to end (`tests/mode2d_view.rs`, headless
    adapter, no golden): tiles painted through the agent methods show their tileset's colors in the
    front pane of the real editor window, on the correct sides.
11. Input (`mode2d/input_tests.rs`, scripted events through an `egui::Context`, no window): a click
    paints one cell; a drag fills the line as one undo entry and paints the cell the button went down
    on even when the first sample is cells away; Shift erases and Alt paints nothing; leaving the pane
    mid-drag joins the line on return, and a release outside it ends the stroke; leaving the mode or
    losing the pane mid-drag keeps the undo entry; the status line sits on an opaque backing with at
    least 4.5:1 contrast. The 2D tab's
    palette, flips, Erase, Grid, 2D mode, layers, Save map and the unsaved-edits question respond to
    clicks, and a long palette scrolls to its last row with no drift.

## 9. Out of scope

- ~~2D lights (parked by `specs/22` § T2.10).~~ Unparked by ADR-15277: point, spot and ambient lights,
  normal-mapped sprites and hard shadows from occluder polygons are § 16; what stays deferred is listed in
  § 16.8.
- ~~Sprites and entities of a 2D scene other than the edited map inside the editor pane.~~ Unparked by
  ADR-15277: the 2D scene view draws, picks and moves every 2D entity (§ 17).

Still out of scope after ADR-15277: a scripting language other than Rust and the logic graph (§ 14.3);
skeletal 2D animation (bones and mesh deformation of sprites); a dedicated 2D particle system (until it
exists, particles are short-lived animated sprites spawned by gameplay code or the logic graph); 2D global
illumination; a dedicated 2D narrow phase in the physics core (§ 18.4).

Built since the first pass (§ 12, ADR-2597): Wang corner sets, isometric, staggered and hexagonal
maps, cooked `.autotile.ron`, Tiled's Wang sets, and multi-cell stamps; since ADR-2714 (§ 13): the pane
clock for animated tiles, geometric auto-tile neighbors, Tiled objects in world space and XML
`<terraintypes>`.

## 10. Platforms

Pure Rust, no new dependency, no platform code: Linux, Windows and Android aarch64 build the runtime
part (`regia_2d`, `regia_agent`); the editor part is desktop only (Linux, Windows; macOS for testing).

## 11. Performance budget

Painting is authoring work, not per-frame work: `paint` touches the painted cells plus their
8-neighbourhood (≤ 9× the cells); a 64 × 64 stroke resolves ≤ 4 356 cells, each 8 lookups. A whole
1024 × 1024 layer `apply_layer` is ~1 M resolutions (one pass, no allocation per cell); `tracing`
spans `autotile.paint` and `autotile.apply_layer` cover both. The runtime frame cost is unchanged.

The editor pane visits only visible cells and draws at most 200 000 quads a frame
(`MAX_VIEW_QUADS`); past that, on orthogonal maps, it draws every Nth cell N times larger, with
sampled cells on multiples of N so they do not swim while panning. Isometric, staggered and hexagonal
maps are not stride-sampled: they stop at the budget (ADR-2597 item 9). The span `mode2d.paint_overlay` covers it.

## 12. Orientations, Wang corner sets, cooked rules and stamps (ADR-2597)

**Orientations.** `.tilemap.ron` v2: `orientation` is `Orthogonal`, `Isometric`,
`Staggered(axis, index)` or `Hexagonal(axis, index, side_length)`. `regia_2d::grid` converts between
cells and map pixels (+Y down) for each; `TileMapAsset` wraps it for the world (+Y up, origin at the
bottom-left of the map's box): `pixel_size`, `tile_world_rect` (the cell's bounding box),
`tile_world_outline` (4 or 6 points), `tile_world_center`, `cell_at_world` (the cell whose diamond or
hexagon holds the point). The map box is `w·tw` by `h·th` (orthogonal) and `(w + h)·tw/2` by
`(w + h)·th/2` (isometric). A stagger or hexagon with axis Y is `w·tw` by `(h − 1)·(th + s)/2 + th`,
plus `tw/2` on the width only when a shifted row exists: index Odd shifts a row when `h > 1`, index
Even when `h > 0`. Axis X swaps the roles (the extra half tile is `th/2` on the height, and the shift
test uses `w`). `s` is the hexagon side length (0 for staggered diamonds). A one-row Odd stagger
therefore has no half-tile overhang. Tile images
draw from the bottom-left of the cell's box. Draw order is back to front: row by row, left to
right, except column-staggered maps, which go by the top edge of the cell. The Tiled importer reads
`orientation`, `staggeraxis`, `staggerindex` and `hexsidelength` (`.tmx` and `.tmj`).

`TileMapAsset::pixel_size` rounds fractional box extents upward to whole pixels (saturating at
`u32::MAX`). `tile_world_rect` returns `f64` corners; tile batching keeps double precision through
the entity transform and culling, then converts to the GPU's `f32` coordinates (ADR-4634). A map
with far-away cells must be translated/rebased near the world origin to retain pixel detail when
rendered; absolute GPU world coordinates and camera positions still have `f32` precision.

**Wang corner sets.** `Layout::WangCorner([u32; 16])` (`.autotile.ron` v2). `regia_asset_pipeline::
tiled_wang` imports Tiled's corner, edge and mixed Wang sets (and JSON terrains) as `WangCorner`,
`Edge16` and `Blob47` terrains; see ADR-2597 for the slot mapping and the nearest-mask fill.

**Cooked rules.** `regia cook` stores each `.autotile.ron` as a `CookedAutoTileSet`;
`AutoTiles::load_from_server` / `tilemap.autotile_register { path }` read it from the pak.

**Stamps.** `regia_2d::stamp::Stamp` (copy, rotate and mirror with flip bits, clipped paste). Runtime
agent methods `tilemap.stamp_copy`, `tilemap.stamp_paste`; editor method `editor.tile_stamp`, the
`Stamp` brush, Ctrl-drag copy and the 2D tab buttons.

**Tests.** `grid/tests.rs`: center round trip for every orientation and stagger setting over a grid of
cells; sample points against the drawn outlines (no overlaps, every pick inside its outline); map box
against cell boxes; draw order; culling ranges cover every intersecting cell. `autotile/tests.rs`:
Wang corner masks on a block, order independence, validation, the v1 file through the migration.
`stamp/tests.rs`: flip bits against a pixel picture for all eight flag sets and all ops, composition
laws, clipped paste, errors. `tests/tilemap_orientations.rs` (asset pipeline): hand-written `.tmj` /
`.tmx` / `.tsx` / `.tsj` fixtures import to the expected cells, orientations and Wang layouts; the
cooked rules load equal to the raw file.

## 13. Pane animation clock, geometric neighbors, object space and old terrains (ADR-2714)

**Pane clock.** `regia_editor::mode2d::AnimClock { playing, elapsed }` is the pane's own clock
(`Mode2d::clock`). It moves only by an explicit `Duration`: `tick(dt)` while playing (the pane feeds
it the frame time), `step(dt)` unconditionally (agents, tests), `reset()`. The pane shows an animated
tile with `regia_2d::batch::animated_tile(set, local, clock.time_ms())`, the function the sprite
pass calls with `Time::elapsed().as_millis()`, and `time_ms()` is the same whole-millisecond
conversion; after the same fixed steps the pane and a running game show the same frame. Play/pause
and Rewind are in the 2D tab; agents use `editor.mode2d_set { clock: { play?, reset?, step_ms? } }`
and read `clock: { playing, time_ms }` from `editor.mode2d_get`. Applied order: reset, step, play.

**Geometric neighbors.** `Orientation::neighbor_cells(x, y)` returns the nine pattern slots
(`NW N NE / W C E / SW S SE`) of the auto-tile rules as signed grid coordinates, per geometry:

| Geometry | Neighbors |
|---|---|
| Orthogonal, isometric | the 8 grid neighbors (isometric: the grid's compass, rotated 45° on screen) |
| Staggered, axis Y | `W` `E` = `(x∓1, y)`; `N` `S` = `(x, y∓2)`; diagonals `(x+d, y∓1)` with `d ∈ {−1, 0}` on `west` and `{0, +1}` on `east`: shifted rows `NW`,`SW` = `x`, `NE`,`SE` = `x+1`; unshifted rows `NW`,`SW` = `x−1`, `NE`,`SE` = `x` |
| Staggered, axis X | the same with x and y swapped: `N` `S` = `(x, y∓1)`; `W` `E` = `(x∓2, y)`; shifted columns `NW`,`NE` = `y`, `SW`,`SE` = `y+1`; unshifted `NW`,`NE` = `y−1`, `SW`,`SE` = `y` |
| Hexagonal, axis Y (pointy) | the six edge neighbors: the staggered diagonals plus `W` `E`; no `N` `S` |
| Hexagonal, axis X (flat) | the six edge neighbors: the staggered diagonals plus `N` `S`; no `W` `E` |

A shifted row (axis Y) or column (axis X) is an odd one for `StaggerIndex::Odd` and an even one for
`Even` (rows and columns count from 0). Hexagons with side length 0 are staggered diamonds. A slot with
no neighbor never matches: `#` fails and `.` holds. `Edge16`, `WangCorner` and `Blob47` read the same
slots (N E S W / the corners / all eight), so on hexagons they are meant for `Rules` terrains; the slot
map keeps them well defined. `paint` re-resolves the painted cell's neighbors in the same set (the
relation is symmetric). A rule set is the same on every orientation; only the neighbor lookup differs.

**Object space.** Tiled stores object positions in map pixels on orthogonal, staggered and
hexagonal maps, and in grid units scaled by the tile height on isometric ones.
`Orientation::object_to_map_pixels(grid, p)` (and `map_pixels_to_object`) converts; polygon points,
absolute, convert one by one (the map is affine). `TileMapAsset::object_world_position(&MapObject)`
returns the map-local world position (+Y up, origin at the map box's bottom-left). The `.tilemap.ron`
object stays as Tiled wrote it (no format change); tile objects keep the bottom-left anchor.

**Old terrains.** Tiled 1.0 XML `<terraintypes>` (plus each tile's `terrain="tl,tr,bl,br"`) in a
`.tsx`, an external tileset of a `.tmx`, or an embedded one, import as the equivalent `corner` Wang
set: terrain `i` is color `i + 1`, the four corner indices fill the corner slots. The result equals the
`WangCorner` terrain of the hand-written Wang set (`tiled_objects_terraintypes.rs`).

**Tests.** `grid/tests.rs`: the neighbor table for odd and even rows and columns, both indices, both
axes; symmetry and on-screen closeness for every orientation. `autotile/tests.rs`: an auto-tile result
on small pointy and flat hex maps (differs from the grid result), paint equals apply, undo.
`mode2d/tests.rs`: after N fixed steps the pane's tile frame equals the runtime's (`regia_app::Time`),
pause, step, loop, the `clock` parameter. `tiled_objects_terraintypes.rs`: isometric, staggered and
hexagonal object positions to world coordinates from tmx built in the test; terraintypes equal the
Wang set (terrain, layout, painted block), in a tsx, an external and an embedded tileset.

## 14. Complete 2D (v0.9.4, ADR-15277): scope and principles

**Goal.** A game maker who picks a 2D template in the new-project wizard can build, run and package a complete
2D game (levels painted from tiles, animated characters, collisions, lights, sound, a HUD and menus) on every
shipping platform, either working in the editor alone, letting the agent drive, or mixing both, without
touching a 3D tool. §§ 14–22 specify what that still needs.

### 14.1 Inventory at the v0.9.4 base

| Area | Exists (paths) | Missing (section) |
|---|---|---|
| Sprites | `regia_2d::sprite::Sprite` (atlas region, tint, flips, size, 9-slice, anchor), instanced pass `regia_2d::render` + `batch` (WindowOverlay layer, one nearest sampler), `sprite.list` / `sprite.get` | sort layers and y-sort (§ 19.5); a filter choice per sprite (§ 19.3); normal maps (§ 16.2) |
| Sprite animation | `regia_2d::animation` (`Animation`, `AnimatedSprite`), `regia_2d::frame_clip` (`.data.ron` `SpriteClip`), editor frame-animation editing | nothing blocking; clip drop from the content browser (§ 17.7) |
| Atlases | `.atlas.ron` v2; cook packing in `regia_asset_pipeline::atlas_cook` (texture_packer, deterministic order, trim, extrude) | per-platform page cap and normal-map companion pages (§ 19.4, § 16.2) |
| Tile layers, tilesets | `regia_2d::tilemap` (`.tilemap.ron` v2: orthogonal, isometric, staggered, hexagonal), Tiled import, per-tile data `regia_2d::tile_data` (`regia.collision_polygons`, `regia.navigation_polygons`, `regia.occlusion_polygons`, `regia.alternatives`), editor tileset editor | runtime consumers of the tile shapes: collision (§ 18.3) and occlusion (§ 16.3); per-layer sort layer and y-sort (§ 19.5) |
| Auto-tiling, stamps | §§ 2–5 and 12 (`regia_2d::autotile`, `tilepatterns`, `.autotile.ron` v2, Edge16, Blob47, Rules, WangCorner), `tilemap.*` methods | nothing |
| Ortho camera | `regia_2d::camera` (`OrthoCamera`, `Camera2dView`, `PixelPerfect`, `Letterbox`), `regia_framework::camera::ortho` (`Camera2d`, `Camera2dFollow`, screen↔world), `view2d.get` | project-level defaults (§ 15); smooth sub-pixel scrolling (§ 19.2) |
| Pixel snapping | camera snap to virtual pixels (`DrawSettings::snap`), integer-scaled virtual target with letterbox | sprite position snapping at extraction (§ 19.2) |
| 2D physics | `regia_physics::platformer2d` (kinematic actors and solids, one-way tiles); `regia_physics::physics2d` (rapier2d behind the `physics2d` feature, not on the Strict closure); Regia Physics `regia_phys_core` with `MotionLocks` (v0.9.0) | planar Regia Physics facade (§ 18); tile colliders (§ 18.3) |
| 2D audio | `regia_audio::spatial::direction_pan`, per-voice pan (`SoundInstance::set_pan`) | a 2D listener convention (§ 15.4) |
| UI | `regia_ui` (`.ui.ron` screens, HUD, pause screen), `samples/hud_draw2d` | nothing 2D-specific; UI resolution rule (§ 19.1) |
| 2D lights | none (parked until ADR-15277) | § 16 |
| Editor | `regia_editor::mode2d` (front ortho view, tile, terrain, stamp and pattern brushes, 2D tab, tileset and auto-tile editors, pane clock, guides, layers), `editor.mode2d_*`, `editor.tile_*`, `editor.tilemap_*`, `editor.tileset_*` | a 2D scene view that draws, picks and moves sprites, lights and occluders (§ 17); 2D layout for 2D projects (§ 15) |
| Project | none: `regia new` templates are 3D (`blank`, `first_person`, `third_person`, `top_down` is a 3D overhead camera, `quick`, `net_game`) | the `[game2d]` table (§ 15) and two 2D templates (§ 20) |

The pending tileset-maintenance work (ADR-14153: `editor.tileset_merge`, `editor.tileset_remap`, scene tiles
synced by `Sprite2dPlugin`) is assumed merged before the v0.9.4 changes start; nothing here depends on it.

### 14.2 Principles

1. **One tool surface.** Every action a user takes in the 2D editor has an agent method with the same
   effect and the same undo entry, and every agent method has a visible control (spec 23 § 1). The game maker
   chooses how much the agent does: drive everything, assist, or nothing; the engine does not assume either.
2. **Visual plus agent; gameplay stays Rust.** Gameplay is Rust and the logic graph (spec 102). The 2D templates
   ship one logic graph each so a beginner can change behavior without code; no new scripting language.
3. **No new format family.** 2D lights, occluders, sort layers and planar bodies are reflected components
   saved in `.level.ron` like every other component; project settings are a `Regia.toml` table (not a frozen
   content format, as `[game]` and `[runtime]`); tile-level data uses the existing free-form `regia.*`
   properties of `.tilemap.ron` v2 and `.tsx`. No frozen format changes shape (specs/12 § 4a).
4. **Off means unchanged.** A project without `[game2d]`, without lights and without sort-layer components
   renders exactly as at the base: every existing 2D golden stays bit-identical.
5. **Deterministic where it simulates.** Planar physics in Strict mode is on the det-sim closure (no FFI, no
   XPBD, § 18.2); rendering-only features (lights, sorting, snapping) are deterministic per platform and do not
   feed simulation state.

## 15. 2D project mode

### 15.1 The `[game2d]` table

A project is a 2D project when its `Regia.toml` has a `[game2d]` table. The 2D templates write it; `editor.project2d_set`
and Project Settings ▸ 2D add or change it in an existing project. Every key is optional.

```toml
[game2d]
virtual_resolution = [480, 270]
pixels_per_unit = 16
pixel_art = true
scale_mode = "integer"
smooth_scroll = false
snap_sprites = true
clear_color = [0.08, 0.08, 0.10, 1.0]
sort_layers = ["background", "world", "characters", "fx", "foreground"]
grid = [16, 16]
gravity = [0.0, -980.0]
audio_range = 640.0
lighting = false
```

| Key | Default | Meaning |
|---|---|---|
| `virtual_resolution` | none (window resolution) | The pixel-perfect target size; sets `DrawSettings::pixel_perfect`. |
| `pixels_per_unit` | `1` | Source pixels per world unit; the snapping and physics length unit derive from it. |
| `pixel_art` | `true` when `virtual_resolution` is set, else `false` | Picks the defaults of `filter`, `snap_sprites` and camera snap (§ 19). |
| `filter` | `"nearest"` if `pixel_art`, else `"linear"` | Default texture filter of sprites and tiles (§ 19.3). |
| `scale_mode` | `"integer"` | `"integer"` (largest whole scale, letterbox the rest) or `"fractional"` (fill one axis, nearest-filtered blit). |
| `smooth_scroll` | `false` | Sub-pixel camera offset at blit time (§ 19.2). |
| `snap_sprites` | `pixel_art` | Round sprite draw positions to the virtual pixel grid (§ 19.2). |
| `clear_color` | `[0, 0, 0, 1]` | Clear color of the 2D target (sRGB-encoded). |
| `sort_layers` | `["default"]` | Named sort layers, back to front (§ 19.5). |
| `grid` | the active tile map's tile size, else `[16, 16]` | Editor grid and grid snap step in world units. |
| `gravity` | `[0, −9.81 × pixels_per_unit]` (world units per s²) | Gravity of the planar physics world and the default of `platformer2d`; the templates write their own value. |
| `audio_range` | half the virtual width in world units | Distance at which a 2D emitter is silent (§ 15.4). |
| `lighting` | `false` | Turns on the 2D light pass (§ 16); with it off, lights are ignored and the pass is skipped. |
| `light_bands` | `0` | Posterizes the light into this many steps; `0` is smooth (§ 16.3). |
| `ui_resolution` | `"window"` | `"window"` draws UI at window resolution; `"virtual"` draws it into the virtual target (§ 19.1). |

Unknown keys are ignored (later settings can join the table); a key of the wrong type logs
`game2d_settings_invalid` with the key and keeps that key's default. `docs/formats/regia-toml-game2d.md`
documents the table in the style of `regia-toml-game.md`.

### 15.2 What the table switches

- **Runtime.** `Sprite2dPlugin` reads the table once at start (from `$REGIA_PROJECT` or the nearest
  `Regia.toml`) into the `regia_2d::Game2dConfig` resource and seeds `DrawSettings`, the default `Camera2d`
  (orthographic, pixel-perfect when `virtual_resolution` is set) and, when the planar physics plugin is added,
  its length unit and gravity. Code may replace the resource at run time; the table is only the start value.
- **Editor.** A 2D project opens in the 2D layout (§ 17.1): the 2D scene view instead of the perspective
  viewport, the 2D tab docked, Project Settings ▸ 2D showing the table. `View ▸ 3D layout` stays available
  (a 2D game may still hold 3D content); the choice is remembered per project in the editor layout file.
- **Packaging and the wizard.** `regia package` needs nothing new. The wizard (spec of the getting-started
  lane) filters templates by a `dimension` tag (`"2d"` or `"3d"`) that each template declares (§ 20.3).

### 15.3 Agent surface

| Method | Params | Result |
|---|---|---|
| `game2d.get` (runtime) | — | `{ config: Game2dConfig, source: "regia_toml" \| "default" \| "code" }` |
| `editor.project2d_get` | — | `{ is_2d, config, path }` |
| `editor.project2d_set` | any subset of the § 15.1 keys, or `remove: true` | `{ config, written }`; one undo entry; writes `Regia.toml` keeping comments and order of other tables |

Errors: `game2d_bad_params` (wrong type or out of range: zero resolution, `pixels_per_unit` ≤ 0, an empty or
duplicate sort layer name), `game2d_no_project` (no `Regia.toml` found).

### 15.4 2D audio

With `[game2d]` present, the default audio listener follows the active `Camera2d`: an emitter's pan is
`clamp((emitter.x − camera.x) / (view half-width), −1, 1)` through `direction_pan` with the listener's right
vector +X, and its gain falls off with the 2D distance to the camera center, reaching silence at `audio_range`
(the existing attenuation curves, evaluated on the XY distance; z is ignored). Non-positional sounds (music,
UI) are unchanged. `audio.listener_info` reports `mode: "camera2d"`. Nothing new is needed in the mixer.

## 16. 2D lights

### 16.1 Components

All live in `regia_2d::light` and are reflected components (saved in levels, edited with `editor.set_property`).
Coordinates are world units in the XY plane; lights affect sprites and tiles whose sort layer is in their
`layers` mask.

| Component | Fields (defaults) |
|---|---|
| `AmbientLight2d` (resource, or a component on the camera entity, which wins) | `color: [f32; 3]` (`[1, 1, 1]`), `intensity: f32` (`1.0`, so a scene with lights but no ambient setting starts fully lit; dark scenes lower it) |
| `PointLight2d` | `color` (`[1, 1, 1]`), `intensity` (`1.0`), `radius` (`128.0`), `falloff: f32` (`1.0`, exponent of the smooth falloff), `height: f32` (`32.0`, the light's distance above the plane for normal mapping), `shadows: bool` (`false`), `layers: u32` (`u32::MAX`) |
| `SpotLight2d` | the `PointLight2d` fields plus `inner_angle` (`0.35` rad), `outer_angle` (`0.6` rad); the cone points along the entity's local +X after its rotation about Z |
| `Occluder2d` | `polygon: Vec<[f32; 2]>` (local space, at least 2 points), `closed: bool` (`true`), `self_lit: bool` (`true`: pixels inside the polygon are not shadowed by it), `layers: u32` (`u32::MAX`) |
| `SpriteNormalMap` | `atlas: String`: the normal-map atlas whose sprite names match the sprite's atlas (§ 16.2) |

Shading per pixel: `light = ambient + Σ color × intensity × atten(d) × cone × shadow × ndotl`, with
`atten(d) = (1 − saturate(d / radius)^2)^(2 × falloff)` (zero at `radius`, smooth at the edge), `cone` a
smoothstep from `outer_angle` to `inner_angle`, `ndotl = max(dot(n, normalize(vec3(light − p, height))), 0)`
with `n = (0, 0, 1)` when the sprite has no normal map, and `shadow ∈ {0, 1}` (§ 16.3). The result multiplies
the sprite color; values above 1 are kept in the accumulation target and clamp at composite.

### 16.2 Normal-mapped sprites and tiles

- **Sprites.** The cook packs a sprite sheet's companion normal images (`name_n.png` beside `name.png`, or an
  atlas source entry's `normal` image) into a second set of pages with the same rects as the color pages, and
  writes them as a second cooked atlas `name.normal.atlas.ron` (the existing cooked `SpriteAtlas` shape, no new
  fields). `SpriteNormalMap { atlas }` names it; the sprite pass looks up the same sprite name. A missing name
  logs `sprite_normal_missing` once and the sprite shades flat.
- **Tiles.** A tileset property `regia.normal_image` (relative path, the same tile grid as the color image)
  supplies tile normals; the tile pass samples it at the tile's UV with the flip bits applied to the normal's
  X and Y (a horizontal flip negates n.x; diagonal turns `(n.x, n.y)` into `(−n.y, −n.x)`, ADR-17643).
- Normals are tangent-space with +Y up in image space (art tools' "OpenGL" convention), stored linear (not
  sRGB). The cook validates an image's size equals its color image and refuses with `atlas_normal_size`.

### 16.3 Occluders and shadows

- **Sources.** `Occluder2d` components, and every tile whose per-tile data holds `regia.occlusion_polygons`
  (already parsed by `regia_2d::tile_data`), on layers whose property `regia.casts_shadows` is not `false`.
  Tile occluders are built per 16 × 16-cell chunk on load and on edit (the map's change events), merged into
  segment lists, never per frame.
- **Technique: polar shadow maps.** For each shadowed light, the occluder segments inside its radius are
  rasterized into one row of a shadow texture: column = angle around the light (`SHADOW_RES = 512` columns over
  2π), value = nearest occluder distance (`R16Float`; `R32Float` where 16-bit float render targets are missing).
  The light pass compares a pixel's distance to the row's value at its angle (`shadow = d ≤ stored + bias`).
  This is a public, widely documented 2D lighting technique; the implementing work item records its source in
  `docs/provenance.md`.
- **Pixel art.** Lighting is evaluated at the 2D render resolution (the virtual target when pixel-perfect), so
  light and shadow edges fall on art pixels; `Game2dConfig::light_bands` (default `0` = off) posterizes the
  light into N steps for a banded look.
- **Hard shadows only** pre-alpha (§ 16.8). One shadow row per shadowed light per frame.

### 16.4 Render path

With `lighting` on and at least one light visible: (1) the sprite pass writes color to the existing 2D target
and normals to a second target of the same size (`Rgba8Unorm`); (2) the shadow pass draws the rows of the
shadowed lights; (3) the light pass draws one quad per light bounded by its radius (additive into an
`Rgba16Float` accumulation target cleared to the ambient color; `Rgba8Unorm` scaled by ½ where the format is not
blendable); (4) the composite multiplies color by light and continues into the existing blit. With `lighting`
off, or no visible light, steps 1–4 are skipped and the pass is the base pass (principle 4). WGSL lives in
`regia_2d`; Metal, Vulkan, DX12 and GLES paths use only formats in the base capability set.

### 16.5 Budgets

| Target | Visible lights | Shadowed | Light + shadow GPU time |
|---|---|---|---|
| Desktop reference (`docs/06-testing-and-ci.md` § 8) at 1920×1080, virtual 480×270 | 128 | 32 | ≤ 0.5 ms |
| Steam Deck, same virtual size | 64 | 16 | ≤ 1.0 ms |
| Android reference phone (Mali) and iPhone | 32 | 8 | ≤ 1.5 ms |

Past the cap, lights are kept by `intensity × visible area` (ties by entity order); the rest are dropped for
that frame and `Frame2dStats::lights_dropped` counts them. Spans: `sprite2d.lights`, `sprite2d.shadow_rows`,
`sprite2d.occluders_rebuild`. CPU per frame: culling and sorting of the lights only (occluder chunks are
cached).

### 16.6 Agent surface

| Method | Params | Result |
|---|---|---|
| `light2d.list` (runtime) | `limit?` (500) | `{ total, lights: [{ entity, kind, position, color, intensity, radius, shadows, visible }], ambient, dropped }` |
| `light2d.get` (runtime) | `entity` | one light with every field |
| `light2d.occluders` (runtime) | `entity?` (a map or an occluder entity), `rect?` | `{ segments, chunks: [{ map, chunk, segments }] }` for checking tile occlusion data |
| `editor.light2d_place` | `kind` (`"point"` \| `"spot"` \| `"ambient"`), `position: [x, y]`, any § 16.1 field | `{ entity }`; one undo entry |
| `editor.occluder_edit` | `entity`, `op` (`"set"` with `polygon` \| `"insert"` with `index`, `point` \| `"move"` with `index`, `point` \| `"remove"` with `index`) | `{ polygon }`; one undo entry per call |

Field edits use `editor.set_property` like every component. Errors: `light2d_bad_params`, `light2d_not_light`,
`occluder_bad_polygon` (fewer than 2 points, non-finite, more than 4 096 points).

### 16.7 Tests

See § 21 items 4–7.

### 16.8 Deferred past the alpha

Soft shadows (penumbra filtering of the shadow row), light cookies (textured lights), emissive sprites that
cast light, shadows cast by sprite alpha without an occluder polygon (an occluder-from-alpha cook tool), light
bouncing and 2D global illumination, height-aware shadows (occluders with a height), and per-light shadow
resolution. Each would extend § 16 without changing the components' existing fields.

## 17. Editor: the 2D scene view

### 17.1 Layout

In a 2D project (or after `editor.set_viewport { layout: "2d" }`), the main viewport is the **2D scene view**:
the front orthographic view of § 6 (looking down −Z, +X right, +Y up) with no perspective pane, no quad layout
and no Z gizmo handles. Zoom steps through whole multiples of the virtual pixel (1×, 2×, 3×, …; Ctrl+wheel gives
free zoom) so pixel art stays crisp while editing; a rectangle shows the game camera's virtual frame. The 2D tab
stays docked. `B` (tile mode) works as in § 6; with tile mode off, the view edits entities.

### 17.2 Drawing

The view renders the level's sprites, tile maps, lights (with `lighting` on) and the selection through
`regia_2d::render_offscreen`, the same shader and sort as the game, into a pane texture, so what the view shows
is what Play shows. The edited map's live document (§ 6) draws on top while tile mode is on, so unsaved strokes
show at once. Overlays: occluder and collider outlines (Show ▸ Occluders, Show ▸ Colliders), light radii and
cones for the selection, sort-layer tint (Show ▸ Sort layers), the grid.

### 17.3 Picking and selection

A click selects the front-most entity under the cursor in draw order whose drawn rect contains the point and
whose source texel there has alpha ≥ 0.5 (pixel-accurate picking); repeated clicks on the same spot cycle
through the overlapping entities. Box select picks every entity whose drawn rect intersects the box. Locked
entities and hidden sort layers are not pickable. `world.pick` with `view: "2d"` and a `point: [x, y]` (world)
or `screen: [x, y]` (pane pixels) answers the same entity the click would select.

### 17.4 Gizmos

Move (X arrow, Y arrow, free square), rotate (ring about Z), scale (X, Y, uniform corner) and a rect tool that
edits `Sprite::size` (9-slice aware) and keeps the anchor. Lights show a radius handle and, for spots, two cone
handles; occluders and planar colliders show vertex handles (double-click an edge to insert, Delete to remove).
The agent drives move, rotate and scale with `editor.gizmo_drag` (in the 2D view `translate` takes `[x, y]`,
rotation is about Z only and `scale` takes `[x, y]`; a Z component is refused with
`mode2d_axis_locked`), and every other handle with `editor.handle2d_drag { entity, handle, to: [x, y] }`
(`handle`: `rect_<edge or corner>`, `radius`, `cone_inner`, `cone_outer`, `vertex:<index>`); both make the same
undo entry and apply the same snapping as the mouse.

### 17.5 Snapping

Three independent snaps, toggled on the toolbar and by `editor.set_snap`: **pixel** (positions to `1 /
pixels_per_unit`; on by default in pixel-art projects), **grid** (positions to `grid`, sizes to whole cells) and
**rotation** (15°; 90° with Shift). Holding Ctrl while dragging inverts the grid snap for that drag.
`editor.set_snap` gains `pixel: bool`, `grid2d: [w, h]` and `rotation2d_deg`; the answer reports all three.

### 17.6 Outliner

In a 2D project the outliner adds the columns Sort layer and Order (`editor.outliner_columns`); dragging rows
inside one sort layer rewrites `order` (one undo entry), dragging onto another layer's header moves the
entities to that layer. `editor.sort_layer_set { entities, layer, order? }` does the same for the agent.
`editor.outliner_rows` reports `sort_layer` and `order` per row.

### 17.7 Placement

Dragging a sprite from an atlas in the content browser spawns an entity with `Sprite` at the drop point
(snapped); dropping a frame clip spawns an `AnimatedSprite`; dropping a tile map spawns a `TileMap` entity, and
selecting a `TileMap` entity loads its `.tilemap.ron` into the § 6 document, so tile painting works on maps
placed in the level. `editor.sprite_place { atlas, sprite? | clip?, position, sort_layer?, order? }` and the
existing `editor.spawn` / `editor.duplicate` are the agent's equivalents.

### 17.8 Play in editor

`editor.play` in a 2D project runs the game in the view with the game's `Camera2d`, pixel-perfect target and
letterbox, exactly as a packaged build; Stop restores the edit view, camera and selection. Pause, step and
`editor.play_state` behave as in 3D. Screenshots (`editor.screenshot`) of the 2D view, in edit or play, are the
agent's way to check its work.

### 17.9 Agent surface summary

New: `editor.project2d_get` / `editor.project2d_set` (§ 15.3), `editor.view2d_get` (`{ center, zoom,
integer_zoom, virtual_frame, tile_mode }`), `editor.view2d_set` (`center?`, `zoom?`, `frame: "selection" \|
"level" \| "camera"`), `editor.sprite_place`, `editor.sort_layer_set`, `editor.light2d_place`,
`editor.occluder_edit`, `editor.collider2d_edit` (§ 18.5), `editor.handle2d_drag` (§ 17.4). Extended: `editor.set_viewport` (`layout: "2d"`),
`editor.set_snap`, `editor.gizmo_drag`, `world.pick`, `editor.outliner_columns`, `editor.outliner_rows`.
Unchanged and reused: `editor.select`, `editor.spawn`, `editor.duplicate`, `editor.set_property`,
`editor.set_transform`, `editor.play` / `stop` / `pause` / `play_state`, `editor.screenshot` and the tile
methods of § 5. New error codes: `mode2d_not_2d_view` (a 2D-only parameter outside the 2D view),
`mode2d_axis_locked` (a Z translation or an X/Y rotation in the 2D view), `mode2d_unknown_sort_layer`,
`mode2d_bad_zoom`, `mode2d_unknown_handle`. Each method gets a guide page section, a contract row and a
coverage call (spec 23 § 8).

## 18. 2D physics (ADR-15277)

### 18.1 Decision

Rigid-body 2D physics is **Regia Physics constrained to the XY plane** (`regia_physics::planar2d`), not a
second solver. `platformer2d` stays as the kinematic arcade path (actors and solids, exact pixel movement), and
is what the platformer template uses for the player. The rapier2d wrapper `physics2d` is deprecated: it stays
behind its cargo feature through the alpha for existing games, gets no new features, and is not used by
templates or docs.

### 18.2 Mapping onto the 3D core

- Every planar body is a `regia_phys_core` body at z = 0 with `MotionLocks { linear_z, angular_x, angular_y }`
  locked (the core zeroes inverse mass along Z, the X and Y rows and columns of the world inverse inertia, and
  the matching velocities).
- Shapes: `Circle(r)` → `Sphere(r)`; `Capsule2d { half_height, radius }` → `Capsule` along local Y;
  `Box2d` and `ConvexPolygon` → a `Hull` extruded to the slab `z ∈ [−slab/2, slab/2]`; `Polygon` (concave) →
  a `Compound` of convex hulls from a deterministic ear-clip and merge at creation. `slab` is the cell width of
  `[game2d] grid` in world units (the size of a typical object), the same for every body, so side faces always face each
  other and contact normals lie in the plane. The facade drops the z component of normals and contact points it
  reports (debug builds assert `|n.z| < 1e-5`).
- Modes: Strict and Fast as in spec 142. Joints: revolute (about Z), prismatic (in the plane), distance, weld
  and mouse/target joints map to the core's joints with the locked axes.
- Queries: ray, shape cast, point and AABB overlap in 2D, answered by the core's queries on z = 0.

### 18.3 Tile colliders

Tiles with `regia.collision_polygons` (and full-cell tiles marked `regia.solid = true`) become static
geometry, built per 16 × 16-cell chunk: one `Compound` per chunk for planar physics, and solid rects plus
polygons for `platformer2d` (which today takes hand-registered solids). `regia.one_way = true` tiles stay a
`platformer2d` feature pre-alpha. Editing a tile rebuilds only its chunk. Chunk build order is by chunk
coordinates, so the static set is identical on every machine.

### 18.4 Why not a dedicated 2D solver

One solver to maintain, test and harden; the Strict mode's cross-target bit identity, the det-scan closure,
sleeping, CCD and events come for free; `MotionLocks` already exists with tests. The cost is contact rows: an
extruded hull pair can produce four manifold points where a 2D solver would produce two. Budget: 2 000 planar
bodies at 60 Hz in Fast mode within 2.0 ms per step on the desktop reference, and 500 bodies within 2.0 ms on
the Android reference phone. If the budget fails, the planned fix is a 2D narrow phase in the core that writes
two-point manifolds into the same solver (deferred, not needed for the alpha).

### 18.5 Determinism, API, agent

- `planar2d` and `platformer2d` are on the det-scan lockstep closure (spec 142 det rules: no FFI, no
  XPBD in the strict core, no hash-map iteration, deterministic transcendentals). A pinned `StateHash` after
  N Strict steps of a fixed scene must match on Linux, Windows, Android aarch64 and macOS.
- Rust: `Planar2dPlugin`, components `RigidBody2d` (reusing the `physics2d` names so a game moves by changing
  the import), `Collider2d`, `Velocity2d`, resource `PlanarWorld2d`, messages `Collision2d`. The plugin reads
  gravity and the length unit from `Game2dConfig`.
- Agent: `physics2d.bodies` (`limit?`), `physics2d.raycast` (`from`, `dir`, `max?`, `layers?`),
  `physics2d.step_hash` (the world `StateHash`), `physics2d.stats`; editor: `editor.collider2d_edit`
  (same ops as `editor.occluder_edit`). Errors: `physics2d_bad_params`, `physics2d_not_body`,
  `physics2d_bad_shape`.

## 19. Pixel-art correctness

### 19.1 Integer scaling

`PixelPerfect::scale_for` already picks the largest whole scale ≥ 1 that fits and `Letterbox` centers it;
`scale_mode = "fractional"` fills the limiting axis instead (nearest-filtered blit, uneven pixels accepted).
UI draws at window resolution by default (crisp text at any scale); `ui_resolution = "virtual"` in `[game2d]`
draws it into the virtual target for an all-pixel look.

### 19.2 Pixel-perfect camera and sprite snapping

- The camera snaps to whole virtual pixels (exists, `DrawSettings::snap`). With `smooth_scroll = true` the
  target is rendered one virtual pixel larger on each axis and the blit starts at the fractional part of
  the view's left and top edge times the scale, so a slow pan moves smoothly while the art stays on its pixel
  grid. The picture stays inside the letterbox and moves against the camera.
- With `snap_sprites`, extraction rounds each sprite's and tile layer's draw position to the virtual pixel grid
  (`round(x × ppu) / ppu`, ties away from zero) after the transform is composed; simulation positions are
  untouched. Rotated or scaled sprites snap their pivot only.

### 19.3 Texture filtering

The 2D pass gets a nearest and a linear sampler; a batch breaks on a filter change as on a texture change.
`[game2d] filter` sets the default; the `SpriteFilter { mode }` component overrides one sprite; a tileset
property `regia.filter` overrides a tileset. Pixel art never uses mipmaps; linear-filtered atlases cook with
mipmaps and an extrude of at least 1 (the cook warns `atlas_extrude_linear` when a linear atlas has 0).

### 19.4 Atlas packing

Exists: deterministic packing with trim and extrude (`atlas_cook`). Added: the platform profile's page cap
(4 096 on Android and iOS, 8 192 on desktop; a sheet that does not fit spills to more pages, never downscales),
companion normal pages with the color pages' rects (§ 16.2), and `atlas.pack_report` (`{ pages, occupancy,
largest_free_rect }`) for the agent and the cook log.

### 19.5 Sorting and sort layers

- `SortLayer2d { layer: String, order: i32 }` puts a sprite or tile map in a named layer of
  `[game2d] sort_layers`; `YSort2d { offset: f32 }` sorts within the layer by the pivot's world Y (lower Y in
  front), offset added.
- Sort key: (layer index, `order`, y-sort key, z, submission order); the base order (z, then submission) is
  the tail of the key, so entities without the components sort exactly as at the base (principle 4). In a layer
  and order that mixes y-sorted and other quads, the y key orders only two y-sorted quads. Any other pair goes by
  z, then submission; where these rules contradict each other through a third quad, a quad without y-sort is drawn
  after every y-sorted quad it covers.
- Tile layers take `regia.sort_layer`, `regia.order` and `regia.y_sort` layer properties; a y-sorted tile layer
  emits each tile with its cell row as the y key, so tall tiles (trees, walls) sort with characters in
  top-down games.
- An unknown layer name logs `sort_layer_unknown` once and sorts in layer 0.

## 20. 2D templates

### 20.1 `platformer_2d`

A side-view platformer: a tile-painted level with auto-tiled ground, one-way platforms and a hazard layer; a
player on `platformer2d` with coyote time, jump buffering and variable jump height; an animated sprite with
idle, run, jump and fall clips; coins and a score in the HUD; a patrolling enemy; a checkpoint and respawn;
pause screen and quicksave; parallax background layers; a camera with `Camera2dFollow` dead zone. One logic
graph (`coin.logic.ron`: on overlap → add score, play sound, despawn) for the visual path.

### 20.2 `top_down_2d`

A top-down adventure: a y-sorted tile level (walls with collision polygons, tall props), 8-direction movement
on planar physics with a kinematic player, a melee attack, chasing enemies with health, a key and a locked door,
a torch with a `PointLight2d` and shadowed walls (`lighting = true`) to show the lights, HUD hearts, pause and
quicksave. One logic graph (`door.logic.ron`: key held and overlap → open door, play sound).

### 20.3 What each needs

| Need | `platformer_2d` | `top_down_2d` |
|---|---|---|
| `[game2d]` table (§ 15) | yes | yes |
| Sort layers, y-sort (§ 19.5) | layers | layers and y-sort |
| Tile colliders (§ 18.3) | platformer2d solids, one-way | planar static chunks |
| Planar physics (§ 18) | no (kinematic) | yes |
| 2D lights (§ 16) | no | yes |
| 2D audio (§ 15.4) | yes | yes |
| 2D scene view (§ 17) | yes | yes |

Both templates follow the existing template layout (game, editor, launcher and android crates, `Regia.toml`,
`assets/`, `tests/agent_smoke.rs`), join `TEMPLATE_IDS` and `TEMPLATE_DESCRIPTIONS`, and declare
`dimension = "2d"` in their template metadata for the wizard. Art and sound are original, made for Regia and
licensed CC0 (sprites drawn as small checked-in PNGs, under 256 KiB per template; sounds from the starter
generator), with an entry in the template's credits file. The agent smoke test builds the template, runs it
headless, plays a scripted input sequence (`play.inject_input`) and asserts a game result (a coin collected; the door
opened) and a screenshot that is not blank.

### 20.4 Wizard interface

The getting-started wizard lists templates from `TEMPLATE_DESCRIPTIONS` with their `dimension` tag and a
thumbnail (`assets/thumbnail.png` in each template). This spec owns the two 2D templates; the wizard spec owns
the wizard UI and the beginner path through the logic graph.

## 21. Tests and acceptance (v0.9.4)

Every item below fails on the v0.9.4 base, because the feature it exercises does not exist there.

1. `game2d_config_from_regia_toml`: a `[game2d]` table seeds `Game2dConfig` and `DrawSettings` (virtual
   size, filter, snap, clear); wrong types log `game2d_settings_invalid` and keep defaults; no table → the base
   `DrawSettings`.
2. `sort_layers_order_then_y_then_z`: pinned draw order for sprites over two layers, orders, y-sort and z; a
   frame without the components equals the base order (pinned instance list).
3. `snap_sprites_rounds_draw_positions`: draw positions on the virtual grid, simulation positions unchanged;
   `smooth_scroll` blit offset pinned for fractional camera positions.
4. `light2d_point_spot_ambient_golden`: a lit scene (one point, one spot, ambient, a normal-mapped sprite)
   matches its golden on the headless adapter.
5. `light2d_tile_occlusion_shadows`: a map with `regia.occlusion_polygons` shadows the pixels behind a wall
   (pixel probes), and the chunk rebuild after `tilemap.set_tile` moves the shadow.
6. `light2d_off_is_base`: with `lighting` off, every existing 2D golden is bit-identical.
7. `light2d_budget`: 128 lights, 32 shadowed, on the desktop reference within § 16.5 (perf lane, owed on
   devices).
8. `planar2d_shapes_contact_in_plane`: circle, box, capsule and concave polygon contacts have normals with
   z = 0 and bodies keep z = 0 and no X/Y rotation over 10 000 steps.
9. `planar2d_strict_cross_target_hash`: a pinned `StateHash` after 600 Strict steps of a fixed scene, equal on
   Linux, Windows, Android aarch64 and macOS.
10. `tile_colliders_chunks`: `regia.collision_polygons` become planar static chunks and `platformer2d` solids;
    a falling body lands on a polygon tile; editing a tile rebuilds one chunk.
11. `audio_listener_camera2d`: pan and gain of an emitter left and right of the camera, silence at
    `audio_range`.
12. Editor (`tests/mode2d_scene_view.rs`, headless): a 2D project opens in the 2D layout; a sprite placed with
    `editor.sprite_place` shows in the view's screenshot; `world.pick { view: "2d" }` and a scripted click pick
    the same entity, transparent texels pick through; `editor.gizmo_drag { axis: "x" }` with pixel snap moves by
    whole pixels, one undo entry, and a Z component answers `mode2d_axis_locked`; `editor.sort_layer_set` reorders the outliner rows; Play shows the game camera's
    frame and Stop restores the edit camera.
13. Agent: each new method's success path and every new error code; contract rows and coverage calls.
14. Templates: `regia new --template platformer_2d` and `--template top_down_2d` build, and each
    `agent_smoke` passes headless; each packages for Linux, Windows and Android (macOS and iOS on the Mac).

## 22. Implementation lanes

Total 12 lane-days, above the ~10 lane-day line of the v0.9.4 plan. The longest dependency chain is 6.5
lane-days (`v094-2d-project-config` → `v094-2d-sort-filter-snap` → `v094-2d-lights` → `v094-2d-light-shadows` →
`v094-2d-template-top-down` → `v094-2d-acceptance`); the Order column is the wave (1 + the longest chain of
dependencies before the lane, ADR-15283).
The planar physics work item needs the v0.9.0 physics v2 merge in its base.

| Order | Lane | Scope | Size | Depends on | Crates | Acceptance (§ 21) |
|---|---|---|---|---|---|---|
| 1 | `v094-2d-project-config` | `[game2d]`, `Game2dConfig`, `game2d.get`, `editor.project2d_*`, format doc, 2D audio listener | S (1) | — | `regia_2d`, `regia_audio`, `regia_editor`, `regia_agent` | 1, 11, 13 |
| 2 | `v094-2d-sort-filter-snap` | sort layers, y-sort, filter samplers, sprite snapping, smooth scroll, atlas page cap and pack report | M (1.5) | project-config | `regia_2d`, `regia_asset_pipeline` | 2, 3 |
| 1 | `v094-2d-planar-physics` | `planar2d` facade, shapes, joints, queries, Strict hash test, `physics2d.*` | M (1.5) | v0.9.0 merged | `regia_physics`, `regia_agent` | 8, 9, 13 |
| 3 | `v094-2d-lights` | light components, normal maps (cook and pass), light pass, budgets, `light2d.*` | M (1.5) | sort-filter-snap | `regia_2d`, `regia_asset_pipeline`, `regia_agent` | 4, 6, 7 |
| 4 | `v094-2d-light-shadows` | occluders, tile occlusion chunks, polar shadow rows | M (1) | lights | `regia_2d` | 5 |
| 2 | `v094-2d-tile-colliders` | collision polygons to planar chunks and platformer2d solids; seeds the planar world from `Game2dConfig` | S (0.5) | planar-physics, project-config | `regia_2d`, `regia_physics` | 10 |
| 2 | `v094-2d-editor-scene-view` | 2D layout, offscreen scene drawing, picking, gizmos, snapping, Play/Stop in 2D | M (1.5) | project-config | `regia_editor`, `regia_agent` | 12 (view, pick, gizmo, play) |
| 4 | `v094-2d-editor-tools` | sprite placement, outliner sort columns, light, occluder and collider handles | M (1) | scene-view, lights | `regia_editor`, `regia_agent` | 12 (placement, outliner), 13 |
| 3 | `v094-2d-template-platformer` | § 20.1 with art, logic graph, smoke test, thumbnail | M (1) | project-config, sort-filter-snap, tile-colliders | `regia_templates`, `regia_cli` | 14 |
| 5 | `v094-2d-template-top-down` | § 20.2 with art, logic graph, smoke test, thumbnail | M (1) | planar-physics, light-shadows, tile-colliders | `regia_templates`, `regia_cli` | 14 |
| 6 | `v094-2d-acceptance` | spec 86 truth pass, user-guide 2D first hour page, agent guide pages, the full § 21 run on every platform | S (0.5) | all | docs, `xtask` | 1–14 |

If the alpha date cannot absorb 12 lane-days, the cut that keeps a complete 2D story is 10 lane-days: defer
`v094-2d-light-shadows` (the top-down template keeps its torch, unshadowed; −1), drop `smooth_scroll` and the
pack report from `v094-2d-sort-filter-snap` (−0.5), and limit `v094-2d-editor-tools` to sprite placement and
the outliner columns, leaving light, occluder and collider fields to the inspector and `editor.set_property`
(−0.5). The longest chain becomes 5.0 lane-days (project-config → sort-filter-snap → lights →
top-down template → acceptance).

## As built (ADR-7742): new maps, tileset binding, the rule editor, keyboard

`mode2d::tilemap_new` creates maps (Content ▸ New ▸ Tile map, the 2D tab's **New tile map**, `editor.tilemap_new`)
at the current `.tilemap.ron` version through `TileMapAsset::to_ron`, with tilesets bound from an image or from
another map, and edits the binding and layer order (`editor.tilemap_tilesets`: add, remove, replace, move,
layer_move; tilesets renumber from GID 1 and every tile is remapped; one undo entry each). `mode2d::autotile_editor`
edits one `.autotile.ron` (open, New, save, dirty, undo; ops validated by `AutoTileSet::validate`): rules with a 3x3
neighbor grid, output tiles and flips, add, remove, reorder, preset layout entries, terrains; the preview paints a
scratch map with `BoundAutoTiles::paint`. The palette and a map cursor work from the keyboard. Tests:
`mode2d/tilemap_new.rs` (canonical bytes, runtime load, paint, remap, undo), `mode2d/autotile_editor.rs` (edits then
preview equal the runtime auto-tiler, the 2D brush follows), `mode2d/keys_tests.rs` (synthetic keys paint a cell).
Agent page `book/agents/editor-2d.md`.

## As built (ADR-12836): tileset editing, per-tile data

`regia_2d::tile_data` reads and writes the per-tile fields the `.tilemap.ron` format has no field for, inside the
tile's property map under the reserved `regia.` prefix: `regia.collision_polygons`, `regia.navigation_polygons`,
`regia.occlusion_polygons` (polygons in tile pixels, origin top-left, +Y down, as `x,y x,y ...;x,y ...` with the
shortest `f32` text, so values round-trip exactly; at most 64 polygons of 3 to 1024 points, coordinates within 1e6,
64 KiB per value) and `regia.alternatives` (flip tokens `x`, `y`, `d` and their combinations; an alternative places
the same tile with those GID flip bits). The format and its version are unchanged. Class, collision kind, custom
properties and animation frames use the format's own fields. Runtime consumers of those polygons are
`regia_2d::polygon_consumers` (ADR-15808). Planar static chunks (§ 18.3) and shadow-map occlusion (§ 16.3)
are still separate passes. `mode2d::tileset_edit` edits one tile per undo entry
(`editor.tileset_tile_edit`: class, collision, shape, property, property_remove, animation, animation_grid,
alternatives, clear; an edit that leaves the tile blank drops it; the result is validated before it lands) and lists
tiles (`editor.tileset_tile_get`). `mode2d::tileset_image` cuts a dropped image into a tileset: whole cells at
`margin + i * (tile + spacing)`, non-empty cells by an alpha threshold, the margin and spacing guessed from fully
transparent borders and gutters unless given; `editor.tileset_from_image` adds or replaces the tileset through the
binding edit (one undo entry). The atlas painting UI is ADR-12838 below. Tests: `tile_data::tests`, `mode2d/tileset_image.rs`, `mode2d/tileset_edit_tests.rs`
(every field round-trips through save and reload with undo and redo). Agent page `book/agents/editor-2d.md`.

## As built (ADR-12838): the tileset editor section

`mode2d::tileset_editor` draws the 2D tab's **Tileset editor** section (atlas, tile inspector, and nested **Tileset from image** cutter). The atlas shows
one tileset's cells (only those in view are drawn), each a focusable button named `Atlas tile N`; click, Enter or
Space selects, the arrow keys, Home and End move the selection. The tile inspector edits class, collision kind,
the collision, navigation and occlusion polygons (a canvas with draggable points snapped to whole pixels, edge
clicks insert a point, right-click removes one, plus typed point rows), typed custom properties, animation frames
(a list and Fill from atlas) and the flip alternatives, and clears the tile. The cutter takes a typed, picked or
dropped image, previews the cut (grid, empty cells, guessed or typed margin and spacing) and adds or replaces a
tileset with it. Every data edit is one undo entry (`edit_tile` / `edit_binding`); a drag coalesces into one entry
sealed when it ends. View state is read and set by `editor.tileset_editor`. Tests:
`mode2d/tileset_editor_tests.rs`.


## As built (ADR-14153): tileset maintenance and prefab/scene tiles

`mode2d::tileset_maintenance` adds the **Tileset maintenance** section to the 2D tab and two agent methods
(`editor.tileset_merge`, `editor.tileset_remap`). Atlas merging packs two or more tilesets into one PNG written
atomically, copies per-tile data (class, collision, polygons, alternatives, properties, `scene`, and remapped
animation frames), remaps every tile layer cell and tile object with flip bits intact, and pushes one
`TileMergeCommand` on the global undo stack. The tile ID remap table redirects GIDs or `(tileset, local)` pairs
simultaneously across the open map and selected project `.tilemap.ron` files in one `TileRemapCommand`. The external
files are replaced as one step (every replacement, and a copy of the bytes it replaces, is written before the first
replace; a failed read or write changes no file and pushes nothing), undo and redo replace the files before the open
map changes and do not run when a file cannot be read or replaced (ADR-14395), they leave a file alone when its bytes
are no longer what the remap wrote or when it is the open document with unsaved edits, and a rewritten file that is
the clean open document is what the document shows afterwards.
`output_image` of a merge may not be the image of a tileset of the open map. Project map scanning runs only on demand.

For prefab/scene tiles (WLD-17, closing P-248 on top of ADR-12509), `mode2d::tileset_edit` adds `TileOp::Scene`
(`op: "scene"` in `editor.tileset_tile_edit`, `scene` in `editor.tileset_tile_get`, and `is_blank` preserving
scene-only tiles); `mode2d::tileset_editor` adds the Scene / prefab path editor, Browse/Clear actions, the
**Scene / prefab tiles** collection list, and atlas markers; `mode2d::panel` marks scene tiles in the palette;
`mode2d::overlay_shapes` draws bounded oriented scene-tile markers in the front viewport; and
`regia_2d::scene_tiles` (`sync_scene_tiles` in `Sprite2dPlugin`) instantiates registered scene-tile prefabs as
oriented children of each `TileMap` entity at runtime and reconciles them when the map changes. A scene
tile whose prefab nests a prefab that is not registered yet is picked up when the last one arrives; a
template that fails to instantiate (a nesting cycle) is reported once per pass and tried again only when
the map, its assets or the prefab table changes. Tests:
`regia_editor --test tileset_merge_prefab_tiles`, `mode2d::tileset_maintenance::tests`,
`regia_2d --test scene_tiles_runtime`, and `regia_2d::scene_tiles::tests`.

## As built (ADR-15808): runtime consumers for authored tile polygons

`regia_2d::polygon_consumers` projects `regia.collision_polygons`, `regia.navigation_polygons` and
`regia.occlusion_polygons` into world space (+Y up) through map orientation, layer offset, GID flip bits and
the tilemap entity's `GlobalTransform`, normalizes outer rings counter-clockwise and holes clockwise, and
publishes 16×16-cell chunks on `TilePolygonConsumers`. `Sprite2dPlugin` runs `sync_tile_polygons` in
`PostUpdate` after `sync_scene_tiles` and before `extract_2d_frame`. A steady frame compares a per-map
fingerprint and does not rebuild. An invalid edit records `PolygonSyncDiagnostic` and leaves that shape
kind's last committed chunks in place. `regia.casts_shadows = false` on a tile layer skips occlusion polygons
only. This is the data planar chunks (§ 18.3) and shadow maps (§ 16.3) read; those passes are not wired here.
Tests: `regia_2d::polygon_consumers::tests`.
