# Editor 2D mode

The editor's 2D mode (`docs/specs/86-2d-toolkit.md` § 6, ADR-1889) paints tiles and auto-tiled
terrains onto a `.tilemap.ron` in the front orthographic view. It edits the map **source file** (the
document), not the copy a running game has loaded: `editor.tilemap_save` writes it back and the asset
watcher re-cooks it. For edits inside a running game use the runtime `tilemap.*` writes
([2D](2d.md)).

Registered by `regia_editor::mode2d` (editor only).

| Method | Params | Result |
|---|---|---|
| `editor.mode2d_get` | — | `{ active, map, rules, layer, brush, grid, dim_others, hover, origin, view, stamp, clock, undo_depth }` |
| `editor.mode2d_set` | `active?`, `map?`, `discard?`, `rules?` (path or `null`), `layer?`, `brush?`, `grid?`, `dim_others?`, `clock?`, `reload_images?`, `origin?` | the new state |
| `editor.tile_stroke` | `cells: [[x, y], …]` (≤ 65 536), `erase?` | `{ changed, undo_depth }` |
| `editor.tile_stamp` | `action` (`copy` / `transform` / `clear`), `rect?: [x0, y0, x1, y1]`, `op?` | `{ stamp, brush }` |
| `editor.tilemap_save` | `path?`, `overwrite?` | `{ path, bytes }` |
| `editor.tile_scene_tiles` | — | `{ count, tiles: [{ layer, x, y, tile, scene, quarter_turns, mirrored, rotation, center }] }` |
| `editor.tilemap_new` | `path`, `size?`, `tile_size?`, `layer?`, `tilesets?`, `discard?` | `{ path, bytes, version, tilesets, layers }` |
| `editor.tilemap_tilesets` | `op` (`add` / `remove` / `replace` / `move` / `layer_move`), `tileset?`, `source?`, `layer?`, `to?` | `{ done, tilesets, layers, layer, undo_depth, tile_objects_without_tile }` |
| `editor.tileset_candidates` | — | `{ candidates }` |
| `editor.autotile_get` | — | `{ doc, terrain, rule, preview, undo_depth }` |
| `editor.autotile_open` | `path`, `discard?` | the rule editor's state |
| `editor.autotile_new` | `path`, `tileset?`, `discard?` | the rule editor's state |
| `editor.autotile_edit` | `op`, `terrain?`, `rule?`, `cell?`, `value?`, `pattern?`, `tile?`, `flip?`, `at?`, `to?`, `index?`, `name?`, `layout?`, `border?`, `seed?`, `tileset?` | the state and `{ done }` |
| `editor.autotile_save` | `path?`, `overwrite?` | `{ path, bytes }` |
| `editor.autotile_preview` | `terrain?`, `cells?`, `rect?`, `size?` | `{ size, tiles, gids }` |
| `editor.autotile_select` | `terrain?`, `rule?`, `size?`, `cells?`, `rect?` | the rule editor's state |

- **Paths** are relative to the editor project's root, or absolute under the project or the temp dir (the document
  rule of [Request paths](safety.md#request-paths), ADR-7388: `path_outside_project` otherwise; a level's
  `TileMap.map` that leads out of the project names no map). `map` must be a `.tilemap.ron`;
  Tiled sources (`.tmx`, `.tmj`) are edited in Tiled. Loading a map while the loaded one has unsaved
  edits fails with `mode2d_unsaved` unless `discard: true`.
- **`map`** in the state: `path`, `size` (tiles), `tile_size`, `dirty` (unsaved edits),
  `layers` (`index`, `name`, `kind` = `tiles` / `objects`) and `tilesets` (`name`, `first_gid`,
  `tile_count`, `columns`, `image`, `loaded`, `error`). A tile's gid is `first_gid` + its local id.
  `layer` is the tile layer strokes paint into (`{ index, name }`); loading a map picks its first
  tile layer.
- **`tilesets[].error`** says why an image is missing: not found, not an image, or larger than the
  GPU's texture limit. Its tiles then draw in flat colors; painting still works.
  `reload_images: true` decodes the images again after they change on disk.
- **`view`**: `{ tiles, stride }` of the front pane's last frame. An orthogonal map draws at most
  200 000 tiles: a far zoom sets `stride` above 1 and draws every Nth cell. Isometric, staggered
  and hexagonal maps do not stride-sample; they stop at 200 000 quads and leave `stride` at 1.
- **`rules`** is an `.autotile.ron` ([format](../../docs/formats/autotile-ron.md)); the state shows its
  `path`, `tileset` and `terrains`. It must fit the map (`mode2d_bad_rules` otherwise).
- **`brush`**: `{ "tile": gid, "flip": { "x", "y", "diagonal" } }` (a raw tile), `{ "terrain": name }`
  (the painted cells and their 8 neighbours re-resolve to edge and corner tiles; on staggered and hexagonal maps the
  neighbors are the geometric ones of `docs/specs/86-2d-toolkit.md` § 13) or `{ "erase": true }`
  (with rules loaded, the neighbours re-resolve too) or `{ "stamp": true }` (the copied stamp).
- **Orientation**: the state's `map.orientation` is `orthogonal`, `isometric`, `staggered` or
  `hexagonal`. Picking (`hover`), the grid, the hover outline and the tiles' draw order follow it:
  a click lands in the diamond or hexagon under the pointer. An orthogonal grid is full-span axis
  lines, drawn only when the grid is on, each tile is at least 4 px on screen, and both sides are
  at most 1024. Isometric, staggered and hexagonal maps outline each cell, up to 16 384 cells,
  under the same grid and tile-size checks. A larger map still draws its bounds.
- **Stamps**: `editor.tile_stamp` with `action: copy` and `rect` takes a rectangle of the active
  layer into the stamp and selects the stamp brush (`brush: { "stamp": true }`); `transform` with
  `op` (`rotate_cw`, `rotate_ccw`, `rotate_180`, `flip_x`, `flip_y`) turns it, flip bits included;
  `clear` drops it. Painting with the stamp brush pastes it centered on every painted cell, as one
  undo entry per stroke (`editor.tile_stroke`). Empty stamp cells leave the map alone. In the pane,
  Ctrl-drag selects the rectangle and copies it on release; the 2D tab has Rotate, Flip and Drop.
  The state shows `stamp: { width, height }`.
- **Turned tiles and scene tiles** (tilemap v3, ADR-12509): a tile brush also takes
  `{ "tile": gid, "quarter_turns": 0-3, "mirrored": bool }` (clockwise quarter turns after an
  optional left-right mirror) instead of `flip`; both write the cell's flip bits, and the brush in
  the state reports `quarter_turns` and `mirrored` beside `flip`. The 2D tab's Rotate left and
  Rotate right buttons turn the tile brush the same way. A tile whose tileset entry names a
  `scene` (a relative `.prefab.ron` or scene path) is a scene tile: `editor.tile_scene_tiles`
  lists every painted one on a visible tile layer with its cell, scene, orientation, instance
  `rotation` (radians, counter-clockwise, map space) and the cell `center` the instance is placed
  at. `mode2d_no_map` when no map is loaded. A game places the instances from
  `TileMapAsset::scene_tiles`.
- **`origin`**: world position of the map's bottom-left corner. Loading a map takes it from a
  `regia_2d::TileMap` entity whose asset path ends the file path, else `[0, 0, 0]`.
- Turning the mode on, or loading a map, switches the viewport to its front pane and frames the map
  on the next frame.
- **`editor.tile_stroke`** is one undo entry: `editor.undo` restores every cell exactly and
  `editor.redo` paints them again. Every cell is checked before anything is written.
- **`editor.tilemap_save` and `editor.autotile_save`** refuse (`mode2d_disk_changed`,
  `autotile_disk_changed`) and write nothing when the file changed on disk since it was opened or saved;
  `overwrite: true` keeps the open document.
- **`editor.tilemap_save`** writes atomically (a temporary file, then a rename). With `path` it writes
  a copy and the document stays dirty.
- **Saving the level saves the map too.** `editor.save_level` (and File → Save level, and the save
  on close) also writes the 2D mode's map to its own `.tilemap.ron` when it has unsaved edits; the
  answer's `tilemap_saved` is that path, or `null` when the map was clean or none is loaded.

In the viewport: `B` toggles the mode, left-drag paints (a tile brush fills every cell on the pointer's
path; a stamp lands once on each new cell the pointer enters, not on the cells between samples; a stroke
stays on the layer it started on), Shift erases (including a stamp erase, which fills the line), `,` / `.`
step the layer, `[` / `]` the terrain. The
front pane draws the document's tiles, then the map bounds, the tile grid (when a tile is at least
4 px on screen), the hover cell (`hover` in the state) and a preview of the tile brush. Placement,
flips, layer offset and opacity match Play. Animated tiles show the frame of the **pane clock**
(`clock` in the state: `{ playing, time_ms }`, starts paused at 0 ms, so a fresh pane shows each
tile's first frame). Turn it on with the 2D tab's *Play animations* box (Rewind goes back to 0) or
`editor.mode2d_set {"clock": {"play": true}}`; `{"clock": {"step_ms": 250}}` advances it by exactly
250 ms whether it plays or not (at most 3 600 000), `{"reset": true}` rewinds; they apply in the order
reset, step, play. The pane picks the frame with the same function and millisecond conversion the
game uses, so after the same steps both show the same frame (an agent can step, capture, compare).
A bad `clock` is `mode2d_bad_params`. Sprites other than the map are not drawn: Play shows those.

The **2D** tab shows the same state to a person: the mode, grid and **Dim other layers** switches, Open map…, Save map,
Reload images, Open rules…, Clear rules, the layers, Erase, the terrains, the flips, the **New tile
map**, **Tilesets and layers** and **Auto-tile rules** sections, the map cursor and the tile
palette. `B` focuses it when no map is loaded.

## New tile maps and the tileset binding

(ADR-7742.) **`editor.tilemap_new`** writes a new `.tilemap.ron` at the current format version
through the format's own writer and opens it in the 2D mode: `size` is `[width, height]` in cells
(1..=4096, default `[16, 16]`), `tile_size` the cell in pixels (default `[16, 16]`), `layer` the name
of its one empty tile layer (default `ground`), `tilesets` a list of sources. A source is
`{ "image": path, "tile_size"?: [w, h], "name"? }` (an image cut into whole cells; columns and count
follow from its pixel size, the name defaults to the file stem) or `{ "map": path, "tileset": name }`
(a tileset of another `.tilemap.ron`). Image paths in the file are relative to the new map's folder.
An existing `path` is refused (`mode2d_bad_params`) and nothing is written; so is a path that is not a
`.tilemap.ron` (`mode2d_not_tilemap_ron`), or unsaved edits of the loaded map without `discard: true`
(`mode2d_unsaved`). Content ▸ New ▸ Tile map (`editor.create_asset` with kind `"tilemap"`) writes
the default map with no tileset; the 2D tab's **New tile map** section takes every field and picks
the tileset from a list.

**`editor.tilemap_tilesets`** edits the loaded map's binding as one undo entry: `add` (`source`),
`remove` (`tileset`, by name or index), `replace` (`tileset`, `source`), `move` (`tileset`, `to`) and
`layer_move` (`layer` by name or index, `to`; layers are bottom first). Tilesets are renumbered in list
order, each keeping the unused GIDs that sat before it (a map imported with gaps keeps its raw GIDs
after an add or a same-size replace; a map without gaps stays compact from GID 1), and every tile of
every layer (and every tile object) is remapped with its flip bits; tiles of a removed tileset, and
tiles whose local id the replacement does not have, become empty. A tile object in that case stays
in the map with GID 0; `tile_objects_without_tile` counts such objects in the answer so they can be
given another tile or deleted. Keeping them is by design (ADR-13278): dropping the object would
lose its name, class, position and properties without the author deciding, and undo restores the
old binding with the tile. Tileset names stay unique (rule sets bind by name). The active layer follows a move.
`editor.undo` restores the map bit for bit. The **Tilesets and layers** section of the 2D tab has the
same buttons (Up, Down, Replace, Remove, Add tileset, Lower, Raise).

**`editor.tileset_candidates`** lists what the picker offers: `{ kind: "image", path }` for each
`.png` and `{ kind: "map", map, tileset, tile_size, tile_count }` for each tileset of a
`.tilemap.ron` under the project's `assets/` folder (at most 512, sorted by path).

## Auto-tile rule editor

(ADR-7742.) The 2D tab's **Auto-tile rules** section edits one `.autotile.ron`
([format](../../docs/formats/autotile-ron.md)) with its own document: `editor.autotile_open` reads a
file, `editor.autotile_new` starts a set (current format version, one rules terrain named `terrain`
whose rule `???/?#?/???` writes tile 0; `tileset` defaults to the 2D map's first tileset) that is
written on `editor.autotile_save`. `editor.autotile_get` shows `doc` (`path`, `dirty`, `version`,
`tileset`, `seed`, `border`, `terrains` with `name`, `layout`, `rules` (`pattern`, `tile`, `flip`),
`tiles` of a preset layout, `fallback`), the selected `terrain` and `rule`, the `preview` grid and
`undo_depth`.

**`editor.autotile_edit`** applies one `op` as one undo entry. The result is validated by the
format's own rules; an invalid edit (a tile another terrain owns, a `.` center) is
`autotile_invalid` and changes nothing. `terrain` is a name or index (default: the selected one).

| `op` | Params | Does |
|---|---|---|
| `set_cell` | `rule`, `cell` (0..9, row by row, top row first), `value` (`#`, `.`, `?`) | sets one neighbor of a rule's 3x3 pattern |
| `set_pattern` | `rule`, `pattern` | replaces the pattern |
| `set_tile` | `rule`, `tile`, `flip?` `{x?, y?, diagonal?}` | sets the rule's output |
| `add_rule` | `tile`, `pattern?` (default `???/?#?/???`), `at?` | inserts a rule |
| `remove_rule` | `rule` | removes it (a terrain keeps one) |
| `move_rule` | `rule`, `to` | reorders (the first match wins) |
| `set_fallback` | `tile` (or `null`) | a rules terrain's fallback |
| `set_entry` | `index`, `tile` | an `edge16` / `blob47` / `wang_corner` entry |
| `add_terrain` | `name`, `layout?` (`rules`, `edge16`, `blob47`, `wang_corner`) | appends a terrain on unused tiles |
| `remove_terrain`, `rename_terrain` | `name` (rename) | |
| `set_border`, `set_seed`, `set_tileset` | `border` (`same` / `empty`), `seed`, `tileset` | |

Patterns the editor writes are canonical: three rows joined by ` / `. When the 2D mode's brush uses
the same file (`editor.mode2d_set rules`), each edit reaches the brush at once.

**`editor.autotile_preview`** paints a terrain over `cells` (or `rect`, or the tab's stored preview
cells) of a scratch map of `size` (1..=64 per side) with the runtime's auto-tiler, the function the
2D brush and `tilemap.paint` call, and returns `tiles` (rows of local ids, `null` = empty) and the raw
`gids` (flip bits included). Nothing changes. The scratch map uses the 2D map's tileset of the rule
set's name, or a placeholder. **`editor.autotile_select`** sets the tab's view state (not undone):
the selected `terrain` and `rule`, the preview's `size` and its painted `cells` / `rect`. In the tab
a click on a pattern cell steps it `?` → `#` → `.` → `?` (the center only `?` ↔ `#`), and a click on
a preview cell paints or clears it.

## Keyboard

The 2D tab works without a pointer (a11y FU-5). Each palette tile is a focusable button named
`Tile <local id>`: with one focused, the arrow keys move the focus one tile (Up and Down by a palette
row, scrolling it into view) and Enter or Space picks it as the brush. The **Map cursor** row
(named "Map cursor") moves a cell with the arrows while it has the focus, shows it as the pane's
hover cell, paints the brush there with Enter or Space and erases it with Delete, one undo entry per
press (as `editor.tile_stroke` with one cell). Pattern-grid cells are named `Neighbor <slot> is <value>`
and preview cells `Preview cell <x>, <y>`.

## Layer focus

The tile layer being painted stands out: while `dim_others` is on (the default), every other tile
layer draws at 35 % of its own opacity in the pane. Nothing dims while the layer tree targets an
object layer. `dim_others` and `grid` are view state: `editor.mode2d_set` changes them with no undo
entry, and the game draws every layer at its own opacity.

The layer keys are palette commands (viewport scope: they act with the viewport focused), so
`editor.keymap_bind` moves them and a user binding replaces the built-in key:

| Command | Key | Does |
|---|---|---|
| `mode2d.layer_next` | `.` (Period) | Selects the next tile layer, wrapping; leaves an object-layer target |
| `mode2d.layer_prev` | `,` (Comma) | Selects the previous tile layer, wrapping |
| `mode2d.toggle_dim_layers` | | Flips `dim_others` |
| `mode2d.toggle_grid` | | Flips the tile grid |

The layer steps need the 2D mode on with a map open; otherwise the status line says so and nothing
changes. `editor.command {"run": "mode2d.layer_next"}` runs the same code as the key.

```text
editor.keymap_bind {"bindings": {"mode2d.layer_next": "Alt+L"}}   # "." no longer steps; Alt+L does
editor.command {"run": "mode2d.toggle_dim_layers"}
editor.mode2d_get {}                                              # dim_others: false
```

## Error codes

Errors are `F0002` with `data.mode2d_error`:

| Code | Meaning |
|---|---|
| `mode2d_bad_params` | A parameter is missing or has the wrong shape. |
| `mode2d_no_map` | No map is loaded (load one with `map`). |
| `mode2d_no_rules` | The brush is a terrain but no rule set is loaded. |
| `mode2d_unknown_terrain` | The rule set has no terrain of that name. |
| `mode2d_bad_layer` | The layer does not exist or is an object layer. |
| `mode2d_outside_map` | A cell is outside the map; nothing was written. |
| `mode2d_bad_gid` | No tileset holds the tile, or it carries flag bits. |
| `mode2d_not_tilemap_ron` | The path is not a `.tilemap.ron`. |
| `mode2d_load_failed` | The map file could not be read or parsed. |
| `mode2d_bad_rules` | The rule set could not be read, parsed or bound to the map. |
| `mode2d_save_failed` | The map could not be written. |
| `mode2d_unsaved` | The loaded map has unsaved edits; save it or pass `discard: true`. |
| `mode2d_bad_stamp` | The stamp rectangle is outside the map, empty or over the size limit, or the stamp does not fit (a tile no tileset holds). |
| `mode2d_no_stamp` | The stamp brush is selected, or a transform asked for, but nothing was copied yet. |
| `autotile_bad_params` | A rule-editor parameter is missing or malformed, an index is out of range, the op does not fit the terrain's layout, or a path is not an `.autotile.ron` (or already exists, for `editor.autotile_new`). |
| `autotile_no_document` | No rule set is open in the rule editor. |
| `autotile_invalid` | The edit would make a rule set the format refuses; nothing changed. |
| `autotile_load_failed` | The `.autotile.ron` could not be read or parsed. |
| `autotile_save_failed` | The rule set could not be written. |
| `autotile_disk_changed` | The rule set changed on disk since it was opened or saved; nothing was written. |
| `mode2d_disk_changed` | The tile map changed on disk since it was opened or saved; nothing was written. |
| `autotile_unsaved` | The open rule set has unsaved edits; save it or pass `discard: true`. |
| `autotile_preview_failed` | The rules do not bind to the preview's tileset. |

## Recipe: paint a walled room and save it

```text
editor.mode2d_set {"active": true, "map": "assets/maps/room.tilemap.ron", "rules": "assets/maps/room.autotile.ron", "layer": "walls", "brush": {"terrain": "wall"}}
editor.tile_stroke {"cells": [[2, 2], [3, 2], [4, 2], [5, 2], [5, 3], [5, 4], [4, 4], [3, 4], [2, 4], [2, 3]]}
editor.mode2d_get {}                 # map.dirty = true, undo_depth + 1
editor.undo {}                       # the whole stroke goes away
editor.redo {}
editor.tilemap_save {}
```

A whole-window capture shows the tiles in the front pane, without Play. After the save, Play the
level and `tilemap.get_tile` the corners: their `local_id`s are the terrain's corner tiles.

## Recipe: a new map, a rule, a preview

```text
editor.tilemap_new {"path": "assets/maps/cave.tilemap.ron", "size": [32, 18], "tile_size": [16, 16], "tilesets": [{"image": "assets/tiles/cave.png"}]}
editor.autotile_new {"path": "assets/maps/cave.autotile.ron"}
editor.autotile_edit {"op": "add_rule", "at": 0, "pattern": "?#? / ?#? / ?#?", "tile": 4}
editor.autotile_preview {"size": [5, 5], "cells": [[2, 1], [2, 2], [2, 3]]}   # tiles[2][2] = 4
editor.autotile_save {}
editor.mode2d_set {"rules": "assets/maps/cave.autotile.ron", "brush": {"terrain": "terrain"}}
editor.tile_stroke {"cells": [[4, 4], [4, 5], [4, 6]]}
editor.tilemap_save {}
```

## Paint tools, random brush, terrain path mode (ADR-7853)

| Method | Params | Result |
|---|---|---|
| `editor.tile_stroke` | adds `tool?` (`paint` / `line` / `rect` / `bucket` / `pick`), `filled?`, `contiguous?`, `random?`, `mode?` (`connect` / `path`) | `{ changed, undo_depth, tool, brush }` |
| `editor.mode2d_set` | adds `tool?`, `rect_filled?`, `bucket_contiguous?`, `random?` (object or `null`), `autotile_mode?` | the new state |
| `editor.mode2d_get` | — | adds `tool`, `rect_filled`, `bucket_contiguous`, `random`, `autotile_mode` |

- **Tools.** `paint` paints `cells` as given (the pane fills the line between pointer samples).
  `line` takes two cells and paints the line between them; `rect` takes two corners and fills the
  rectangle (`filled: false` draws its border); `bucket` takes one cell and fills the 4-connected
  cells that hold the same tile (`contiguous: false`: every such cell of the layer); `pick` with one
  cell makes that cell's tile the brush (an empty cell picks erase, and the random brush turns off),
  with two corners it copies the rectangle into the stamp. With the stamp brush, `line`, `rect` and
  `bucket` tile the stamp over their cells, aligned to the map. Every call is one undo entry. The
  call's `tool`, `filled`, `contiguous`, `random` and `mode` apply to that call only; `editor.mode2d_set`
  changes the tab's own settings.
- **Random brush.** `random: {tiles: [{tile, weight?, flip?}], nothing?, seed?}` (in a stroke call it
  applies whatever the brush is; as the tab's setting it applies to the tile brush):
  each painted cell takes one of `tiles` by weight (default 1), or is left alone with chance `nothing`
  (0 to 1). The pick is a hash of `seed` and the cell, so a call repeats exactly; the pane moves the
  seed after every stroke. 1 to 256 tiles, weights at least 1.
- **Terrain modes.** `connect` (the default) re-resolves the painted cells and every neighbor of the
  same terrain. `path` joins only the cells painted in the same stroke (or call): existing neighbors of
  the terrain keep their tiles and the stroke does not join them.
- **In the pane.** A line or rectangle shows its cells while dragging and lands on release. Ctrl+click
  (any tool) or a click with the pick tool picks the tile; Ctrl-drag or a pick-tool drag picks a
  stamp. A right-click erases the cell under the pointer in every tool (the bucket erases its region);
  a right drag still pans the view. Shift-drag erases with the current tool.

## Layer tree and object layers (ADR-7853)

| Method | Params | Result |
|---|---|---|
| `editor.tile_layers` | `action?` (`list` / `select` / `move` / `object_add` / `object_set` / `object_delete`), `layer?`, `depth?`, `id?`, `object?` | `{ map, layers, active, object_layer, selected_object, id? }` |

- **Typed layers with depth.** `layers` lists every layer with `kind` (`tiles` or `objects`) and
  `depth` (its index: the list is bottom first, so a higher depth draws later). `move` sets a layer's
  depth (`depth` is the new index); the active paint layer and object layer follow their layers. Depth
  is the layer order of the `.tilemap.ron`, so the format does not change.
- **Active target.** `select` with a tile layer makes it the paint layer; with an object layer it
  makes it the edited object layer (and `id` selects an object on it).
- **Objects.** `object_add` adds an object (a fresh map-unique id) with
  `object: {name?, class?, position?: [x, y], size?: [w, h], rotation?, shape?: rect|ellipse|point,
  properties?: {key: bool|number|string}}`, in map pixels with +Y down as the file stores them;
  `object_set` changes the given fields (`properties` entries with `null` are removed);
  `object_delete` removes it. Each change is one undo entry.
- **In the 2D tab.** The Layers tree lists the map's layers top first, each with its kind and depth,
  Raise and Lower buttons, and an object layer's objects under it; the selected object shows its name,
  class, position and size fields, with Add object and Delete object.
- **Why layers are not Outliner rows (by design, ADR-13278).** The Outliner lists the level's
  entities: its rows select, parent, rename, hide and delete entities, and every row action is an
  entity command. A tile or object layer is part of the `.tilemap.ron` document the 2D tab edits,
  not an entity, and a map's objects are records in that file, not entities either. The 2D tab's
  Layers tree is the outline of that document and has the actions a layer has (select, raise,
  lower, the object list, add and delete); `editor.tile_layers` is its agent route. An entity with a
  `TileMap` component, which draws the map in a level, is one Outliner row like any entity.

## Rulers and guides (ADR-7853)

| Method | Params | Result |
|---|---|---|
| `editor.mode2d_guides` | `action?` (`list` / `add` / `move` / `remove` / `clear` / `set` / `snap`), `axis?`, `at?`, `index?`, `rulers?`, `snap?`, `moving?`, `others?`, `tolerance?`, `alt?` | `{ rulers, snap, guides, snap_result? }` |

- Rulers run along the front pane's top and left edges in level units (from the map's bottom-left
  corner, +Y up), drawn with theme colors. Drag from the top ruler for a horizontal guide or from the
  left ruler for a vertical one; drag a guide to move it and drop it on a ruler to remove it. Guides
  are editor view state: they are saved per level in `.regia/editor_view.ron` (`guides_2d`) and never
  written into the map or the level.
- With an object layer active, a click in the pane selects the object under the pointer (empty space
  clears the selection) and a drag moves it, snapping to the guides, then to the edges and centers of
  the layer's other objects or to equal gaps between its neighbors; the alignment lines and spacing
  hints are drawn while dragging. Alt held drags without snapping. A drag is one undo entry. Object
  boxes follow the object's rotation (clockwise about its position, as Tiled turns it): the pane draws
  the turned box, a click hits it and snapping uses its bounds. Dragging works on every
  orientation: the move is taken in level units and written back in the map's object space, which
  on an isometric map is the unrotated grid (Tiled's convention), so the object stays under the
  pointer. Tile tools do not paint while an object layer is active.
- `snap` reports what a moved box would snap to: a guide first (its edges or center within
  `tolerance`), else edge and center alignment with `others`, or equal gaps to its nearest neighbors
  on each side. `snap_result` has the `offset` to add, `to_guide` per axis, the alignment `lines` and
  the equal-spacing hints (`spacing`), each `[x0, y0, x1, y1]`. `alt: true` (Alt held) turns snapping
  off. The pane's object drag uses the same rules (tolerance: 6 pixels at the pane's scale).
- In the 2D tab, the **Rulers and guides** section's **Rulers**, **Snap to guides**, **Add vertical
  guide**, **Add horizontal guide** and each guide's position field and Remove button do the same from
  the keyboard. The **Random brush** and **Patterns** sections open the same way (Tab, then Space).

## Saved patterns (ADR-7853)

| Method | Params | Result |
|---|---|---|
| `editor.tile_pattern_list` | `tileset?` | `{ tileset, path, patterns: [{ name, width, height }], brush }` |
| `editor.tile_pattern_save` | `name`, `tileset?` | the same |
| `editor.tile_pattern_use` | `name`, `tileset?` | the same (`brush` is the stamp) |
| `editor.tile_pattern_delete` | `name`, `tileset?` | the same |

- A pattern is the stamp saved under a name. It is stored with its tileset in a
  `.tilepatterns.ron` next to the tileset's image (`tiles/grass.png` → `tiles/grass.tilepatterns.ron`,
  [format](../../docs/formats/tilepatterns-ron.md)), so every map using the tileset sees it. Cells are
  stored as the tileset's local ids, so a map that gives the tileset another `first_gid` reads it right.
- `tileset` defaults to the tileset of the stamp's first tile, else the map's first tileset.
  `save` replaces a pattern of the same name. Save and delete write the file at once; they are not on
  the map's undo stack (by design, ADR-13278): the pattern file belongs to the tileset and is shared
  by every map that uses it, so an undo in one map's history would rewrite a file other maps and
  other editors read, after the fact. Delete a saved pattern, or save it again, to change it.
  `use` loads the pattern into the stamp and selects the stamp brush.
- In the 2D tab, the **Patterns** section lists the patterns (a button per pattern uses it, its
  Delete button removes it) and saves the stamp under the typed **Name** with **Save stamp as
  pattern**.

### Error codes added

| Code | Meaning |
|---|---|
| `mode2d_no_object` | The object layer has no object with that id. |
| `mode2d_no_pattern` | The tileset has no saved pattern of that name. |
| `mode2d_bad_patterns` | The tileset's `.tilepatterns.ron` cannot be read, parsed or written, the name is blank or too long, or a stamp tile is not in the tileset. A broken file is reported and never overwritten by a list. |

`mode2d_bad_params` also covers a bad `tool`, `mode`, `random`, `filled`, `contiguous`, guide or
object field; `mode2d_bad_layer` a layer that is not an object layer for an object action, or a
depth out of range.

## Recipe: scatter grass in a fenced field

```text
editor.mode2d_set {"active": true, "map": "assets/maps/farm.tilemap.ron", "layer": "ground", "brush": {"tile": 9}}
editor.tile_stroke {"tool": "rect", "filled": false, "cells": [[2, 2], [12, 8]]}           # the fence
editor.tile_stroke {"tool": "bucket", "cells": [[5, 5]], "random": {"tiles": [{"tile": 21}, {"tile": 22, "weight": 3}], "nothing": 0.4, "seed": 1}}
editor.tile_layers {"action": "object_add", "layer": "spawns", "object": {"name": "gate", "class": "door", "position": [112, 32], "size": [16, 16]}}
editor.undo {}                       # the object goes; the grass and fence stay
editor.tilemap_save {}
```

## 2D zoom and framing (ADR-12771)

While the 2D mode is on, the front pane shows a zoom row at its bottom right: **−**, the zoom in
percent (click it to go back to 100 %), **+** and **Integer**. The 2D tab shows the same row for the
main viewport's front pane, followed by **Center on selection** and **Fit selection**. At 100 % one
world unit (one tilemap pixel) covers one physical screen pixel.

- A step multiplies or divides the zoom by √2, so two steps double or halve it; a zoom between
  stops snaps to the nearest stop first. With **Integer** on, the steps visit only whole factors
  (200 %, 300 %, …) and, below 100 %, unit fractions (50 %, 33.3 %, 25 %, …), so pixel art stays
  sharp. The zoom stays between 1/128 and 128.
- With the front pane focused, the bare digit keys pick a zoom preset: 1 = 100 %, 2 = 200 %,
  3 = 400 %, 4 = 800 %, 5 = 1600 %, 6 = 50 %, 7 = 25 %, 8 = 12.5 %, 9 = 6.25 %. Ctrl and Shift
  digits stay camera bookmarks.
- **Center on selection** moves the front pane over the selection's bounds and keeps the zoom.
  **Fit selection** also zooms so the bounds fill the pane with a 10 % margin; with **Integer**
  on it uses the largest integer stop that still fits.
- The palette commands are `view2d.zoom_in`, `view2d.zoom_out`, `view2d.zoom_reset`,
  `view2d.toggle_integer_zoom`, `view2d.center_selection` and `view2d.fit_selection`, all
  bindable in the keymap.

Zoom and framing are view state: nothing goes on the undo stack and nothing is saved in the level.

**`editor.view2d_zoom {step?, zoom?, preset?, reset?, integer_only?}`** reads or changes the
front pane's zoom. `step` is an integer from -64 to 64 (positive zooms in), `zoom` a factor (1.0
is 100 %), `preset` a digit key 1-9, `reset: true` goes back to 100 %, `integer_only` turns the
integer stops on or off. Give at most one of `step`, `zoom`, `preset` and `reset`; with none it only
reads. **`editor.view2d_frame {fit?}`** centers the front pane on the selection, and with
`fit: true` also zooms to fit it. Both return `{zoom, label, integer_only, target, distance,
pane_px}`: `label` is the readout's percent text, `pane_px` the front pane's size in physical
pixels when it was last drawn (1280 × 720 before that).

```text
editor.view2d_zoom {"integer_only": true, "preset": 3}     # 400 %, integer steps
editor.view2d_zoom {"step": -1}                            # 300 %
editor.select {"entities": [4294967301]}
editor.view2d_frame {"fit": true}
```

Errors are JSON-RPC `-32602` (invalid params) with the code in `data.code`:

| Code | Meaning |
|---|---|
| `bad_step` | `step` is not an integer from -64 to 64. |
| `bad_zoom` | `zoom` is not a positive finite number. |
| `bad_preset` | `preset` is not a digit from 1 to 9. |
| `bad_integer_only` | `integer_only` is not a boolean. |
| `bad_params` | More than one of `reset`, `zoom`, `preset` and `step`. |
| `bad_fit` | `fit` is not a boolean. |
| `nothing_selected` | Framing asked for, but nothing is selected. |
| `no_bounds` | No selected entity has bounds or a world position to frame. |
| `no_front_pane` | The main viewport's layout has no pane looking to the front. |

Acceptance: `cargo test -p regia_editor --test zoom_goto_reset nav13`; dispatcher coverage: the
`view2d.*` arms of `every_panel_action_runs_headless` in `agent_parity_shell`.

## The 2D scene view (ADR-15329)

A project whose `Regia.toml` has a `[game2d]` table opens in the 2D scene view: one front
orthographic pane looking down −Z, +X right, +Y up, with no perspective pane, no quad layout and no Z
handles. `editor.set_viewport {layout: "2d"}` turns it on for any project and `{layout: "3d"}` goes
back to the saved 3D layout (View ▸ 3D layout); the choice is remembered per project in
`.regia/view_layout.txt`. The view is drawn by the 2D renderer with the grid, the game camera's
virtual frame (a rectangle the size of `pixel_perfect` or the window at `pixels_per_unit`) and the
selection outline on top. Show ▸ Colliders adds each `Collider2d` outline and the view-plane
projection of each 3D collider. Show ▸ light radii adds a circle for each selected point light and
a cone for each selected spot light. Zoom is pane pixels per virtual pixel: steps go by whole multiples from 1
up and halve below 1, so pixel art stays square; Ctrl+wheel (or `zoom`) takes any value from 1/16 to
64. `tile_mode` reports whether tile editing (`editor.mode2d_set {active}`) is on. The view is view state: nothing goes on the undo stack.

| Method | Params | Result |
|---|---|---|
| `editor.view2d_get` | — | `{ active, layout, center: [x, y], zoom, integer_zoom, virtual_frame: { min, size } \| null, tile_mode, pane: [w, h], pixels_per_unit, playing }` |
| `editor.view2d_set` | `center?: [x, y]`, `zoom?`, `pane?: [w, h]`, `frame?` (`selection` / `level` / `camera`) | the same as `view2d_get` |
| `editor.set_viewport` | `layout: "2d"` or `"3d"` (with the other layouts as before) | adds `view: "2d" \| "3d"` |
| `editor.pick` | `x`, `y` (pane pixels; with `width`/`height` they are rescaled to the pane), `box?: [x0, y0, x1, y1]`, `select?` | in 2D `{ entity \| null, name, point, candidates, view: "2d", method: "2d" }`; with `box` `{ entity, entities, box, view: "2d", method: "2d" }` |
| `world.pick` | `view: "2d"` with `point: [x, y]` (world) or `screen: [x, y]` (pane pixels) | `{ entity \| null, name, point, candidates, view: "2d" }`, the entity a click there selects |
| `editor.gizmo_drag` | in 2D: `axis?` (`x` / `y` / `xy`), `translate?: [x, y]`, `rotate_deg?` (degrees about Z), `scale?: [x, y]`, `shift?`, `invert_grid?` | `{ moved, copies, pivot, view: "2d", translate, rotate_deg, snapped }` |
| `editor.set_snap` | adds `pixel?`, `grid2d?`, `rotation2d_deg?` | adds `pixel`, `pixel_step`, `grid2d`, `grid2d_step`, `rotation2d_deg` |
| `editor.handle2d_list` | `entity` | `{ entity, kinds, handles: [{ kind, id, at: [x, y] }] }` |
| `editor.handle2d_drag` | `entity`, `kind` (`rect`), `handle` (`rect_right`, `rect_top_left`, …), `delta: [x, y]` | `{ entity, kind, handle, size, translation }` |

**Picking.** A click picks the front-most sprite in draw order (higher z first, then the later
entity) whose atlas texel under the point has alpha 128 or more, so clicks through transparent
corners reach the sprite behind. Locked and hidden entities are not pickable. Clicking again
within 2 pane pixels selects the next sprite under the point; `candidates` lists them front to back. `box`
selects every sprite whose bounds meet the rectangle.

**Gizmo and snapping.** In 2D the gizmo moves along X, Y or freely, rotates about Z and scales X and
Y; a third translate or scale component, or a rotation about X or Y, is refused with
`mode2d_axis_locked`. The moved position snaps to the grid when `grid2d` is on (Ctrl, or
`invert_grid: true`, inverts that for one drag), otherwise to 1/`pixels_per_unit` when pixel snap is
on (the default in pixel-art projects). With rotation snap on (`editor.set_snap {angle: true}`)
rotation snaps to `rotation2d_deg` (15° by default), or 90° while Shift (`shift: true`) is held.

**Rect handles.** The built-in `rect` kind's edge and corner handles resize
`Sprite::size`, and the transform moves so the opposite edge stays where it was for the sprite's
anchor. A 9-slice sprite never gets smaller than its border sums. Each drag is one undo entry.
Collider, occluder and light handles join the same registry.

**Play.** Play draws the game's active `Camera2d` (its virtual size and bars); `editor.screenshot`
captures that frame while the game runs and the edit view otherwise. Stop restores the view's
center, zoom and the selection.

```text
editor.set_viewport {"layout": "2d"}
editor.view2d_set {"frame": "camera"}
editor.pick {"x": 320, "y": 180}                          # front-most opaque sprite
editor.pick {"x": 320, "y": 180}                          # the next one under the point
world.pick {"view": "2d", "point": [2.5, 1.0]}
editor.set_snap {"pixel": true, "rotation2d_deg": 15}
editor.gizmo_drag {"axis": "x", "translate": [0.3, 0]}
editor.handle2d_drag {"entity": 4294967301, "kind": "rect", "handle": "rect_right", "delta": [1, 0]}
```

| Code | Meaning |
|---|---|
| `mode2d_not_2d_view` | The method or parameter needs the 2D scene view, and it is off. |
| `mode2d_axis_locked` | A Z component (translate, scale, rotation about X or Y, a 3-element delta) in the 2D view. |
| `mode2d_bad_zoom` | `zoom` is not a finite number from 1/16 to 64. |
| `mode2d_nothing_to_frame` | `frame: selection` with no selected sprite, or `level` with no sprite. |
| `handle2d_unknown_kind` | No 2D handle kind of that name. |
| `handle2d_not_applicable` | The entity has nothing that kind edits (no `Sprite`), or the handle id is unknown. |

Acceptance: `cargo test -p regia_editor --test mode2d_scene_view`.

## Tileset editing (ADR-12836)

| Method | Params | Result |
|---|---|---|
| `editor.tileset_tile_get` | `tileset`, `tile?` | `{ tileset, tile_count, columns, margin, spacing, tiles: [tile] }`; without `tile`, every tile that has data |
| `editor.tileset_tile_edit` | `tileset`, `tile`, `op`, `value?`, `kind?`, `key?`, `count?`, `duration_ms?`, `columns?` | `{ done, tile, undo_depth }` |
| `editor.tileset_from_image` | `image`, `tile_size?`, `margin?`, `spacing?`, `alpha_threshold?`, `trim?`, `name?`, `replace?`, `preview?` | `{ done, tileset: { name, image, tile_size, columns, tile_count }, margin, spacing, cells, empty, undo_depth }` |

A `tile` object is `{ tileset, tile, gid, rect, class, collision, shapes: { collision, navigation,
occlusion }, properties, animation: [{ tile, duration_ms }], alternatives: [{ flip, gid }], scene }`.
`tileset` is a name or an index; `tile` is the local id (`gid - first_gid`).

`editor.tileset_tile_edit` ops (each is one entry on the editor's undo stack; `done` names it):

| `op` | Input | Effect |
|---|---|---|
| `class` | `value`: string | The tile's class (`""` clears it). |
| `collision` | `value`: `empty`, `solid` or `one_way` | The tile's collision kind. |
| `shape` | `kind`: `collision`, `navigation` or `occlusion`; `value`: `[[[x, y], ...], ...]` | The tile's polygons of that kind, in tile pixels (origin top-left, +Y down). Each polygon has 3 to 1024 points, at most 64 polygons; `[]` clears. |
| `property` | `key`, `value`: boolean, number, string, `{ "color": "#rrggbbaa" }`, `{ "file": path }` or `{ "object": id }` | Sets a custom property. An integer value is `int`, any other number `float`. |
| `property_remove` | `key` | Removes a custom property. |
| `animation` | `value`: `[{ tile, duration_ms }]` | The animation frames (`[]` clears; at most 4096). |
| `animation_grid` | `count`, `duration_ms`, `columns?` | `count` frames starting at the tile, `columns` cells per row (default: one row), reading across then down the atlas; `count: 0` clears. |
| `alternatives` | `value`: flip tokens (`x`, `y`, `d`, `xy`, `xd`, `yd`, `xyd`) | The tile's alternative tiles: each places the same tile with those flip bits (`gid` in the result). `[]` clears. |
| `scene` | `value`: relative scene/prefab path string, or `null` / `""` | Sets or clears `TileDef.scene` (relative to the map file). Painted cells place an oriented prefab instance at runtime (`regia_2d::sync_scene_tiles`). |
| `clear` | | Removes every field of the tile. |

- `tile` in the `editor.tileset_tile_edit` result is `null` when a reserved key in the file does not decode.
- Polygons and alternatives are kept in the tile's properties under reserved keys, so they
  round-trip through the frozen `.tilemap.ron` format: `regia.collision_polygons`,
  `regia.navigation_polygons`, `regia.occlusion_polygons` (polygons as `x,y x,y ...;x,y ...`) and
  `regia.alternatives` (flip tokens separated by spaces). The `regia.` prefix is reserved: `property`
  refuses such a key, and `properties` in the result leaves them out.
- A tile with no data left (no class, empty collision, no animation, no properties) is dropped from
  the tileset's tile list.
- `editor.tileset_from_image` cuts an image into a tileset. `tile_size` defaults to the map's cell
  size. A missing `margin` or `spacing` is guessed from the image's fully transparent border and
  gutters (the largest pair that splits both axes exactly with every margin and gutter line clear;
  otherwise 0). A cell is non-empty when a pixel's alpha is above `alpha_threshold` (default 0);
  `empty` lists the empty cells' local ids. `trim` ends the tileset after its last non-empty cell.
  `name` defaults to the image's file stem; `replace` replaces that tileset (dropping its per-tile
  data in one undoable step), otherwise the tileset is added after the map's last one. `preview`
  reports the cut without editing the map. The add or replace is one undo entry.
- Save with `editor.tilemap_save`; undo and redo are `editor.undo` and `editor.redo`.

### Tileset error codes

| Code | When |
|---|---|
| `mode2d_no_map` | No map is open in the 2D tab. |
| `mode2d_bad_params` | An unknown tileset, a tile past the tileset, an unknown `op`, `kind` or flip token, a missing `value`, `key`, `count` or `duration_ms`, a polygon with fewer than 3 points, too many points or polygons, a coordinate that is not finite or past 1e6, an empty or reserved property key, an animation frame past the tileset, an `animation_grid` row past the atlas edge, a duplicate alternative, a `tile_size` that is not `[width, height]` or larger than the image, an `alpha_threshold` over 255, a reserved key in the file that does not decode. Nothing is edited and no undo entry is pushed. |
| `mode2d_load_failed` | `editor.tileset_from_image`: the image is missing, too large or cannot be decoded. |

## Recipe: cut a sheet, give a tile collision and an animation

```text
editor.tileset_from_image {"image": "assets/tiles/props.png", "tile_size": [16, 16], "trim": true}
editor.tileset_tile_edit {"tileset": "props", "tile": 4, "op": "collision", "value": "solid"}
editor.tileset_tile_edit {"tileset": "props", "tile": 4, "op": "shape", "kind": "collision", "value": [[[0, 8], [16, 8], [16, 16], [0, 16]]]}
editor.tileset_tile_edit {"tileset": "props", "tile": 0, "op": "animation_grid", "count": 4, "duration_ms": 120}
editor.tileset_tile_edit {"tileset": "props", "tile": 0, "op": "property", "key": "damage", "value": 3}
editor.tileset_tile_get {"tileset": "props"}
editor.tilemap_save {}
```

## Tileset editor section (ADR-12838)

The 2D tab draws a collapsed **Tileset editor** section under the rule editor (with the atlas, tile
inspector, and nested **Tileset from image** cutter). It edits through the methods above, so every
data change is one entry on the editor's undo stack; the selection, the forms and the cut preview
are view state.

- **Atlas.** The shown tileset's cells in its own grid. Each cell is a button named `Atlas tile N`
  (`Atlas tile N (has data)` when the tile has data, also marked with a dot). Click a cell, or focus
  it and press Enter or Space, to select it; the arrow keys move the selection by a cell or a row,
  Home and End go to the first and last tile. Only the cells in view are drawn.
- **Tile.** Class (a text field that commits when the focus leaves it), collision kind (Empty,
  Solid, One way), **Scene / prefab** (map-relative prefab/scene path with **Browse…** and **Clear**),
  and **Clear tile**. A **Scene / prefab tiles** list under the inspector shows every tile in the
  tileset that names a scene with **Select**, **Paint** and **Remove** buttons; scene tiles also
  carry a diamond marker in the atlas, the 2D palette and the front viewport overlay (with heading
  and mirror ticks). At runtime `regia_2d::Sprite2dPlugin` (`sync_scene_tiles`) spawns registered
  prefabs from `PrefabLibrary` (looked up via `SceneTilePrefabs` or `AssetServer`) as oriented
  children of the `TileMap` entity and reconciles them when the map changes.
- **Shapes.** Pick Collision, Navigation or Occlusion, then a polygon. **Add polygon** adds one
  covering the tile. On the shape canvas (the tile enlarged), drag a point to move it (snapped to
  whole pixels, one undo entry for the whole drag), click an edge to add a point, right-click a
  point to remove it (polygons keep at least 3). Each point also has x and y fields, Remove and
  Insert after. **Remove polygon** and **Clear shapes** remove the current polygon or all of them.
- **Custom properties.** One row per property with an editor for its type and Remove; **Add
  property** takes a key and a type (bool, int, float, string, color, file, object). Keys under
  `regia.` are refused.
- **Animation.** One row per frame (atlas tile, duration), Add frame, Clear animation, and **Fill
  from atlas** (Frames, ms each, Columns: the `animation_grid` op).
- **Alternatives.** One checkbox per flip variant (`x`, `y`, `d` and their combinations).
- **Tileset from image.** An image path (typed, **Browse…**, or a file dropped on the drop zone),
  cell width and height, **Guess margin and spacing** (else Margin and Spacing), Alpha threshold,
  Drop trailing empty cells, Name, and Into (a new tileset or replace one). **Preview** cuts the
  image and draws it with its grid, shading empty cells; **Add tileset** / **Replace tileset** binds
  the preview (one undo entry; **Replace tileset** drops the replaced tileset's per-tile data in
  that undoable step) and is enabled only while the form matches the preview.

| Method | Params | Result |
|---|---|---|
| `editor.tileset_editor` | `tileset?`, `tile?`, `shape?`, `polygon?`, `cut_image?` | `{ tileset, tileset_index, tile, tile_count, shape, polygon, cut: { image, tile_size, auto_grid, preview }, error }` |

`editor.tileset_editor` reads the section's view state, and sets what it is given: `tileset` (a name
or an index; changing it clears the selection), `tile` (a local id, or `null` to clear; its atlas
cell takes the keyboard focus), `shape` (`collision`, `navigation` or `occlusion`), `polygon` (an
index) and `cut_image` (the cutter's image, under the project's path rule). `preview` is `null` or
`{ current, tile_count, cells, empty, margin, spacing }`; `current` is false once the form changed
after the preview. Nothing reaches the undo stack.

### Tileset editor error codes

| Code | When |
|---|---|
| `mode2d_no_map` | No map is open in the 2D tab. |
| `mode2d_bad_params` | An unknown tileset name or index, a `tile` past the tileset or not an integer, an unknown `shape`, a `polygon` that is not an index. Nothing changes. |
| `path_outside_project` | `cut_image` leaves the project (`..`, a drive letter, a symlink out). |

## Tileset maintenance (ADR-14153)

The 2D tab's **Tileset maintenance** subsection (nested inside **Tileset editor**) merges several
tileset atlases into one PNG and runs a tile ID remap table across the open map and selected project
.tilemap.ron` files. Both operations validate every input before writing and push one command onto
the editor's global undo stack. A cross-map remap replaces its external files as one step: every
file is read first, then every replacement and a copy of the bytes it replaces are written, before
the first file is renamed into place. A failed read or write changes no file and pushes nothing; a
rename that fails midway puts back the files replaced before it. Undo and redo replace the files
before they touch the open map: when a file cannot be read or replaced, the step does not run
(nothing changes and the history does not move; `editor.undo` / `editor.redo` answer
`refused: "step_failed"` with the reason in `error`, see [undo and redo](undo-redo.md)). A file is
left alone, logged and named in the section's error line when its bytes are no longer what the
remap wrote (a save made after the remap is kept), or when it is the open document with unsaved
edits or no longer showing its file. A file the step rewrites that is the open document, clean and
showing its file, is what the document shows afterwards; the document stays clean.

| Method | Params | Result |
|---|---|---|
| `editor.tileset_merge` | `tilesets`, `output_image`, `name?`, `columns?`, `skip_empty?`, `remove_sources?`, `overwrite?`, `preview?` | `{ done, preview, tileset: { name, image, tile_size, columns, tile_count, first_gid }, image_size, sources, remapped_cells, remapped_objects, mappings, undo_depth }` |
| `editor.tileset_remap` | `entries`, `maps?`, `include_open_map?`, `preview?` | `{ done, preview, total_cells, total_objects, maps: [{ path, open, cells_changed, objects_changed }], undo_depth }` |

- **`editor.tileset_merge`**: `tilesets` lists two or more distinct tilesets (by name or index) in
  merge order; `output_image` is the project-relative `.png` written atomically (refused if it
  already exists unless `overwrite: true`, and refused when it is the image of a tileset of the
  open map whatever `overwrite` says). `columns` defaults to a near-square grid; `skip_empty`
  drops transparent cells that carry no `TileDef` data and are neither referenced by any layer or
  object nor a frame of an animation. `remove_sources` (default `true`) replaces the merged tilesets and remaps every tile
  layer cell and tile object while preserving flip bits and per-tile metadata (shapes, properties,
  alternatives, remapped animation frames, and `scene`). `preview: true` computes the layout and
  `mappings` (`{ from_tileset, from_tile, from_gid, to_tile, to_gid }`) without writing or editing.
- **`editor.tileset_remap`**: each entry in `entries` is `{ from_gid, to_gid }` (with `to_gid: 0`
  or `null` erasing) or `{ from_tileset, from_tile, to_tileset?, to_tile?, erase? }`. All rules
  apply simultaneously in a single pass so swaps (`1 -> 2` and `2 -> 1`) do not chain, and non-zero
  targets preserve existing cell flip bits. `maps` lists project-relative `.tilemap.ron` paths;
  omitting `maps` targets the currently open map (`include_open_map` defaults to `true` when `maps`
  is omitted). `preview: true` reports per-map change counts without writing. `done` is `null` for
  a preview and when no cell or tile object matched (nothing is pushed then). Undoing a remap
  gives the brush and the stamp back as they were before it (and redoing remaps them again), unless
  another pick or copy changed them since. The 2D tab's **Load from last merge** copies the last
  merge's rules into the table as numeric GID rules. They are checked against GID numbers only: a
  map is refused with `mode2d_bad_params` ("target GID ... does not exist in the map") when a
  source GID it carries has no target GID, but a map whose tilesets are laid out differently and
  still cover the target numbers accepts the rules and silently selects whatever tiles those GIDs
  name there. Load them into a map that carries the merged tileset.

### Tileset maintenance error codes

| Code | When |
|---|---|
| `mode2d_no_map` | `maps` is omitted or empty and the open map is not a target: no map is open, or `include_open_map` is `false`. |
| `mode2d_bad_params` | Fewer than 2 tilesets, duplicate or unknown tileset, non-`.png` or existing `output_image` without `overwrite: true`, an `output_image` that is the image of a tileset of the open map, colliding merged name, oversized output image, empty `entries`, duplicate remap source, or a target tile ID that does not exist in a matched map. |
| `mode2d_not_tilemap_ron` | A path in `maps` does not end with `.tilemap.ron`. |
| `mode2d_load_failed` | A source tileset image or target `.tilemap.ron` cannot be read or decoded, or an external map changed on disk while the remap was applied. |
| `mode2d_save_failed` | The merged PNG cannot be written, or an external `.tilemap.ron` cannot be staged or replaced. No file is replaced then, or the files replaced before a failed rename are put back; when a file could not be put back, the message names it and the staged `.tmp-` copy that holds its previous bytes. |
| `path_outside_project` | `output_image` or a `maps` entry escapes the project directory. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.autotile_get
editor.autotile_open {"path": "<path>"}
editor.autotile_select
editor.handle2d_list {"entity": 4294967301}
editor.handle2d_drag {"entity": 4294967301, "kind": "rect", "handle": "rect_right", "delta": [1, 0]}
editor.mode2d_guides {"tolerance": 0.01}
editor.tilemap_tilesets {"op": "<op>", "to": 4294967301}
editor.tile_pattern_delete {"name": "<name>"}
editor.tile_pattern_list
editor.tile_pattern_save {"name": "<name>"}
editor.tile_pattern_use {"name": "<name>"}
editor.tileset_candidates
editor.tileset_merge {"tilesets": ["ground", "props"], "output_image": "assets/tiles/merged.png", "preview": true}
editor.tileset_remap {"entries": [{"from_gid": 2, "to_gid": 1}], "preview": true}
editor.tile_stamp {"action": "copy"}
editor.tile_scene_tiles
editor.tileset_editor
editor.view2d_get
editor.view2d_set {"zoom": 4}
```
