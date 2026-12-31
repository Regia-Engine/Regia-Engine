# Viewport tools: vertex snap, drop to floor, collider handles, World Settings, log links

ADR-2696. Code: `regia_editor::surface_tools`, `collider_handles`, `world_settings`, `log_links`. The user's view is
[Editor](../user-guide/editor.md). Every edit here goes through the undo stack, one step each (`editor.history` shows it).

## Keys

Each key is a palette command, so `editor.keymap_bind` moves it. A user shortcut replaces the built-in key.

| Command | Key | Does |
|---|---|---|
| `gizmo.vertex_snap` | V (held) | While translating, the pivot goes to the vertex under the pointer. Run from the palette, it stays on until run again |
| `gizmo.vertex_snap_mode` | | Cycles the vertex snap mode: pivot to vertex, vertex to vertex ([Snap extras](#snap-extras-vertex-snap-modes-slide-to-contact)) |
| `gizmo.toggle_vertex_snap_colliders` | | Flips vertex snap onto collision-shape vertices |
| `selection.drop_to_floor` | End | Drops the selection |
| `selection.slide_to_contact` | | Slides the selection along the last move (else the view) until its collider touches a surface |
| `selection.settle`, `selection.separate` | | Drops the selection and lets it come to rest; pushes overlapping selected props apart ([Physics placement](#physics-placement-settle-and-separate)) |
| `gizmo.toggle_grid_snap`, `_angle_snap`, `_scale_snap` | | Flips one tool's snap under the master Snap switch |
| `gizmo.toggle_grid_power_of_two` | | Flips power-of-two grid steps |
| `gizmo.grid_step_double`, `gizmo.grid_step_halve` | Ctrl+], Ctrl+[ | Moves the grid step one rung up or down its ladder |
| `placement.toggle_align_normal` | | Flips "align to surface normal" |
| `collider.toggle_handles` | C | Flips the collider tool |
| `mode2d.layer_next`, `mode2d.layer_prev` | `.`, `,` (2D mode on) | Steps the painted tile layer ([2D editing](editor-2d.md#layer-focus)) |
| `window.world_settings` | | Opens the World Settings tab |
| `camera.fly_forward`, `_back`, `_left`, `_right`, `_up`, `_down` | W, S, A, D, E, Q (held, with the right mouse button) | Flies the camera |
| `outliner.delete`, `outliner.duplicate`, `outliner.group` | Delete, Ctrl+D, Ctrl+G (pointer over the outliner) | Acts on the selection |

Hold commands (`gizmo.vertex_snap` and the fly keys) are read while their key is down; a user chord only moves the key.

## `editor.vertex_snap`

To replay a drag that follows the surface, use [editor.surface_snap_stroke](mesh-brush.md#editorsurface_snap_stroke).

Casts a ray through a pane pixel with the entity's own subtree left out, takes the vertex of the hit triangle nearest the
hit point and moves the entity's pivot onto it. Params: `x`, `y` (required, pixels of a `width`×`height` pane, default
640×480), `entity` (default the primary selection), `apply` (default true; false only reports), `view` (`perspective`,
`top`, `front`, `side`).

```json
{ "method": "editor.vertex_snap", "params": { "entity": 4294967297, "x": 320, "y": 240 } }
```

Returns `{ snapped, entity, position, vertex, triangle, target, target_owner, applied, translation }`; `snapped: false`
means the ray met no drawn mesh, or terrain hid it. Check it worked: the entity's world position equals `position`.

## `editor.drop_to_floor`

Moves each top-level entity straight down onto the first drawn mesh or terrain under its footprint, as one undo step. An
entity sunk into the floor comes back up. Listed entities are not surfaces for each other. A collider with no mesh is not
a surface. An entity with no mesh drops by its collider's outline, or else by its pivot. Params: `entities` (default the
selection), `align` (default the placement option): also turn the entity's up onto the normal of the surface under its
center, then slide straight down until its lowest point along the normal lies in that surface's plane.

```json
{ "method": "editor.drop_to_floor", "params": { "align": true } }
```

Returns `{ placed: [{ entity, from, to, surface, normal, translation, rotation }], missed, align, undoable }`. `missed`
lists what had no surface below it or cannot move. Check it worked: the lowest vertex is within 1 mm of the surface.

## `editor.placement_options`

Reads or sets `align_to_normal` and `vertex_snap`. Returns both. Read permission, like `editor.set_gizmo`. Also
`vertex_mode` and `vertex_colliders` ([Snap extras](#snap-extras-vertex-snap-modes-slide-to-contact)).

## `editor.collider_handles`

Lists a collider's grips with their world positions, and reads or sets the viewport's collider tool. Params: `entity`
(omitted: only the tool state), `enabled` (sets the tool: view state, no undo step; the method is declared read-only,
so a read-only agent may switch the tool, ADR-7699). While the tool is on, the primary selection's collider shows its outline and
grips instead of the transform gizmo. They show where the gizmo would: not in game view, while the terrain tool sculpts, or in
a 2D mode pane. If the tool or the selection changes during a drag, what the drag did so far stays one undo step.

Returns `{ enabled, entity, collider: { shape, offset, half_extents, radius, half_height }, handles: [{ name, position }] }`.

| Shape | Handles |
|---|---|
| Box | `extent_x+`, `extent_x-`, `extent_y+`, `extent_y-`, `extent_z+`, `extent_z-`, `offset` |
| Sphere | `radius_x`, `radius_y`, `radius_z`, `offset` |
| Capsule | `half_height+`, `half_height-`, `radius_x`, `radius_z`, `offset` (axes of the capsule's frame, Y along its length) |
| Other | `offset` |

## `editor.collider_handle_drag`

Drags a grip to a world point through the viewport's drag code. Params: `entity`, `handle`, `to` (`[x, y, z]`), `steps`
(default 4). A size is measured from the shape's center along the grip's axis, so the opposite side moves with it, and stays
at least 1 mm. The whole drag is one undo step; a drag that ends where it began is none. The body pose ignores scale, as the
physics step does.

```json
{ "method": "editor.collider_handle_drag", "params": { "entity": 4294967297, "handle": "extent_x+", "to": [3, 0, 0] } }
```

Returns `{ entity, changed, collider }`.

## `editor.volume_handles`

Lists a volume entity's six box face grips (`extent_x+`, `extent_x-`, `extent_y+`, `extent_y-`, `extent_z+`,
`extent_z-`) with their world positions, and reads or sets the viewport's handle tool (shared with
`editor.collider_handles` and `editor.capture_handles`). Works for every box volume component: post volumes
(`post_volume`), fog volumes (`fog_volume`), reflection probes (`reflection_capture`), decals (`decal`), triggers
(`trigger_volume`), box colliders (`collider`), audio reverb zones (`audio_zone`), and exposure zones
(`exposure_zone`). Params: `entity` (omitted: only the tool state), `enabled` (sets the tool: view state, no undo
step, read permission), `kind` (optional filter when an entity carries more than one volume component).

Returns `{ enabled, entity?, shown?, kind?, center?, rotation?, half_extents?, handles?: [{ name, position }] }`.

```json
{ "method": "editor.volume_handles", "params": { "entity": 4294967297 } }
```

## `editor.volume_handle_drag`

Drags a volume box face grip to a world point through the shared box-handle helper (`regia_editor::volume_handles`,
ADR-14141). Params: `entity`, `handle` (`extent_x+` .. `extent_z-`), `to` (`[x, y, z]`), `symmetric` (boolean,
default `false`), `steps` (default 4, cap 240), `kind` (optional filter).

- `symmetric: false` (default, viewport drag without modifiers): resizes only the dragged side. The opposite face
  stays pinned and the center shifts by half the size change (for colliders/triggers, `offset.translation` shifts and
  the entity `Transform` stays put; for other volumes, `Transform.translation` shifts alongside the component extents).
- `symmetric: true` (holding Alt in the viewport): resizes both sides equally about the initial center.

Every drag previews live and pushes one atomic undo step onto the editor's single `UndoStack` (undo restores both the
component extents and any center shift); a drag that ends where it began pushes none.

```json
{ "method": "editor.volume_handle_drag", "params": { "entity": 4294967297, "handle": "extent_x+", "to": [3, 1, 0], "symmetric": false } }
```

Returns `{ entity, kind, symmetric, changed, center, half_extents }`.

## `editor.world_settings_get`

The current level's `LevelSettings`, as `{ settings, level, dirty }`. `level` is the saved path or null.

## `editor.world_settings_set`

Changes them as one undo step. `settings` merges field by field over the current values, and `null` clears an optional
field; or `reset: true` returns all to the defaults. The next level save writes them. What reads the settings live
changes at once; what a level load applies (game rules, baked GI, lightmap) takes effect when the level opens again. The
viewport's `editor` quality preset keeps its own sky and exposure.

```json
{ "method": "editor.world_settings_set", "params": { "settings": { "gravity": [0, -1.62, 0], "atmosphere": { "preset": "Mars" } } } }
```

Returns the get result plus `changed`.

## `editor.world_settings_panel`

Brings the World Settings tab forward on the next frame. It is not in the built-in layout.

## `editor.log_links`

The links the Output Log finds in `text`, or without it in the recent records (`limit`, default 200). Returns
`{ links: [{ kind, start, end, path, readings, line, col, seq }] }`; `start` and `end` are byte offsets, `kind` is `file` or
`asset`.

- A **file link** is a path followed by `:line` or `:line:col` whose last segment has an extension. With no directory the
  extension must be a source one (`rs`, `wgsl`, `toml`, `ron`, ...), so `example.com:443` is not a link.
- An **asset link** is a path with an asset suffix (`.material.ron`, `.prefab.ron`, `.level.ron`, `.glb`, `.png`, ...) and no
  line number.
- A path with spaces is found when quoted, when it starts from a root (`/`, `./`, `../`, `~/`, `C:\`, `C:/`, `\\`), or when
  each word before the last names a directory (`assets/my models/a b.glb`). Otherwise an unquoted relative path is its last
  word.
- Where the text is ambiguous (`copied /tmp/a to src/b.rs:3`), `readings` lists each, longest first. Opening takes the first
  that exists under the project, its `game/` crate or its `assets/` directory.

## `editor.log_open_link`

Opens a link as a click does. Params: `text` (the log line, or just `path:line`), `index` (default 0), `dry_run`. A request
stays inside the project; a click in the panel may open any existing file.

A file opens in the code editor, an asset the way the Content Browser opens it (`action`: `editor` for a material or anim
graph, `viewer` for a mesh, texture or sound, `prefab`, `level`; other text assets open in the code editor). A level waits
while the current one has unsaved edits, a prefab is being edited or play-in-editor runs; the Output Log says so.

The command is the preference `code.editor_command`: `code`, `zed`, `$EDITOR`, or a template whose `{file}`, `{line}` and
`{col}` substitute per argument. With the preference empty, `[editor] code_editor` of `.regia/agent.toml`, then for this
method `$VISUAL` and `$EDITOR`. It never goes through a shell, and a program with no `{file}` gets `+line file` (so a terminal
editor needs a terminal: `kitty -e nvim +{line} {file}`). On Windows name the script: `code.cmd`.

`editor.prefs_set` refuses `code.editor_command`, so a request can never pick the program.

Returns `{ opened: "file", path, line, col, command }` or `{ opened: "asset", action, path }`.

## View presets, eased moves, pivot, snap, duplicate, menus (ADR-7204)

Code: `regia_editor::viewport_ops` (agent surface `viewport_ops_agent`). Keys in the active viewport pane:

| Key | Does |
|---|---|
| 1, 2, 3, 4 | Perspective, top, front, side view preset of the pane's camera (target and distance kept), eased over 0.25 s |
| F | Frames the selection, eased over 0.25 s |
| Ctrl+0…9 / Shift+0…9 | Stores / recalls (eased) a camera bookmark (bare digits were the recall before ADR-7204) |
| Ctrl+D | Duplicates the selection one metre along +X, one undo step |
| Alt+drag on the gizmo | Duplicates the selection in place, then the copies follow the drag; duplicate and move are one undo step |
| Ctrl (held) | Inverts the Snap toggle while dragging |

The viewport toolbar has the **Pivot** choice (median point, individual origins, active element) and the **Snap** toggle.
A gizmo drag on several selected entities moves the top-level ones: rotation and scale act about the pivot (the mean of
their translations, each one's own origin, or the active entity's origin). Without a GPU the click pick casts a ray against
each drawn mesh (its cached BVH when it has 64 or more triangles) and the terrain, not spheres around entity origins.

The Outliner row has an eye (show or hide in the viewport, one undo step), a lock (a locked entity, or a part of one, is
not picked or box-selected; not saved with the level), a link icon on prefab instance roots and a dot when the instance has
overrides; its context menu has Focus (eased). File has Save all, Recent and Exit; Edit has Cut, Copy, Paste, Duplicate,
Delete and Select all. Every item is also `editor.menu_invoke`.

## `editor.view_preset`

Turns the perspective camera (the world's `EditorCamera`) to a preset with the panel's eased move. Params: `preset`
(required: `perspective`, `top`, `front`, `side`, `bottom`, `back`, `opposite_side`; the last three since ADR-7755), `instant` (default false: jump). Advance the move with
`editor.camera_ease` (a headless editor has no frame clock for it).

```json
{ "method": "editor.view_preset", "params": { "preset": "top" } }
```

Returns `{ preset, from, to, duration }` (cameras as `{ target, distance, yaw, pitch, eye }`). Check it worked: after
`editor.camera_ease { advance: duration }` the camera equals `to` exactly.

## `editor.camera_ease`

Advances the perspective camera's running eased move (a view preset, Focus from the Outliner) by `advance` seconds
(default 0: read only; must be >= 0) and returns `{ camera, active, elapsed, duration }`. The move is a smoothstep in time;
yaw takes the shorter way round; once `elapsed` reaches `duration` the camera is the end pose and `active` is false.

## `editor.set_pivot_mode`

Reads or sets the gizmo pivot: `mode` = `median`, `individual` or `active`. Returns `{ mode }`.

## `editor.set_snap`

Reads or sets the Snap toggle and its steps: `enabled`, `distance` (metres), `angle_deg`, `scale` (each > 0). Returns
`{ enabled, distance, angle_deg, scale }`. `editor.set_gizmo`'s `snap` is the same toggle.

The 2D view adds `pixel` (snap to whole virtual pixels), `grid2d` (snap to the `[game2d]` grid instead) and
`rotation2d_deg` (the rotation step). See [The 2D editor](editor-2d.md).

## `editor.gizmo_drag`

One gizmo drag, as one undo step, over `entities` (default the selection; only the top-level ones move) about the pivot
mode's point. Params: `translate` `[x, y, z]`, `rotate_deg` `[x, y, z]` (applied yaw Y, then X, then Z), `scale`
`[x, y, z]`, `active` (the active entity for pivot `active`; default the selection's primary), `duplicate` (the Alt+drag:
duplicate in place, move the copies, leave the originals). In the 2D view, `axis` limits the move, `shift` snaps the
rotation to 90° and `invert_grid` inverts the grid snap for this drag ([The 2D editor](editor-2d.md)).

```json
{ "method": "editor.gizmo_drag", "params": { "entities": [4294967297, 4294967298], "rotate_deg": [0, 180, 0] } }
```

Returns `{ moved: [{ entity, translation, rotation, scale }], copies, pivot, pivot_mode }`. Check it worked: one
`editor.undo` restores every transform (and removes the copies).

## `editor.menu_invoke`

Runs a File or Edit menu item by path. Params: `path` (required).

| Path | Does | Returns |
|---|---|---|
| `File/Save all` | Saves the open level when it has a path, the 2D mode's dirty tile map, and every other document the Save all dialog can save (prefab in edit mode, material graphs, UI document, shot list). The File ▸ Save all menu item itself opens the dialog: `editor.save_all { dialog: true }` (`book/agents/content-browser.md`) | `{ level, saved, failed: [{ id, error }], skipped }` (`level`: the `editor.save_level` result or null) |
| `File/Recent` | Lists recently opened or saved levels, newest first (kept per project in `.regia/editor_view.ron` since ADR-7275, so the last session's levels are listed) | `{ recent }` |
| `File/Recent/<n>` | Opens entry `n` | `{ opened }` |
| `File/Exit` | The window's close request | `{ exiting }` |
| `Edit/Undo`, `Edit/Redo` | As `editor.undo` / `editor.redo`, with the toast naming the entry | `{ undone, refused }` / `{ redone, refused }` (`refused`: `null`, `"pointer_held"` or `"step_failed"`, see [undo and redo](undo-redo.md#in-the-editor)) |
| `Edit/Copy` | Copies the selected subtrees to the clipboard | `{ copied }` |
| `Edit/Cut` | Copies, then deletes them (one undo step) | `{ copied, deleted }` |
| `Edit/Paste` | Spawns the clipboard with fresh guids at the level root, children under their pasted parents (one undo step); the pasted roots become the selection | `{ pasted }` |
| `Edit/Duplicate` | Ctrl+D | `{ copies }` |
| `Edit/Delete` | Deletes the selection | `{ deleted }` |
| `Edit/Copy attributes` | Copies the primary selection's components for a paste by category | `{ copied }` |
| `Edit/Paste attributes` | Opens the dialog that writes chosen categories onto the selection (see [command safety](command-safety.md)) | `{ open, categories }` |
| `Edit/Select all` | Selects every unlocked entity the Outliner lists | `{ selected }` |

Every result also echoes `path`. Refusals carry `data.menu_error`.

## `editor.outliner_set`

The Outliner toggles of one entity. Params: `entity` (required), `visible` (an undo step), `locked`. Returns
`{ entity, visible, locked, prefab, prefab_overrides }`. `editor.pick` never returns a locked entity, and a hidden one
is not drawn, so it is not picked either.

It also takes `color` (a row color name; `""` or `null` clears it) and `unique` (the saved unique-name marker) and
reports `color`, `unique`, `badges` and `warnings`: see [Outliner rows](outliner.md) (ADR-7772).

## View state per project (ADR-7275)

The editor keeps, per project in `.regia/editor_view.ron` (editor-only; the level file does not change):

- File ▸ Recent (project-relative paths, newest first, ten at most);
- per level: the perspective camera, the camera bookmarks (Ctrl+digit) and the Outliner locks (by `EntityGuid`;
  an entity without one is not saved).

When a level opens, its saved camera, bookmarks and locks come back; a level with no saved state keeps the session's
camera and bookmarks. The file is written when the state changed and 60 frames passed since the last write, when
another level opens, and when the editor exits (`agent.shutdown`, a signal, closing the window). A file written by a
newer editor, or one that does not parse, is read as empty and never overwritten.

## `editor.view_state`

Reads what the editor keeps (read only, no params). Returns
`{ file, exists, level, recent, levels: { <path>: { camera, bookmarks: [{ slot, camera }], locked: [guid], hidden:
[guid], isolated: [guid], layout, active_pane, panes: [{ pane, kind, camera, view_mode, quality, show }] } }, dirty,
read_only, writes, error }` (`hidden` and `isolated`: the editor-only hide, ADR-7770; `layout`: the saved viewport
layout name; `active_pane`: the focused pane index 0-3; `panes`: each pane's view state by pane index 0-3 — `kind`,
`camera` pose/orthographic zoom/field of view, `view_mode`, `quality` preset and non-default `show` flag overrides,
format version 2, ADR-12507, Foundation F2 / ADR-14089). When the level opens, the layout, active pane and every saved
pane are restored while keeping each pane's session clip planes. `level` is the open level's project-relative path once
its state was restored; `dirty` means the editor holds changes the file does not have yet; `error` is `{ code, message }`
of the last read or write failure (`view_state_parse`, `view_state_newer`, `view_state_io`).

```
editor.view_state {}
→ { "file": ".regia/editor_view.ron", "exists": true, "level": "assets/maps/room.level.ron",
    "recent": ["assets/maps/room.level.ron"],
    "levels": { "assets/maps/room.level.ron": { "camera": { "target": [0, 1, 0], "distance": 8, "yaw": 0,
      "pitch": 1.57, "fov_deg": 60 }, "bookmarks": [{ "slot": 3, "camera": { … } }], "locked": ["67e55044-…"],
      "layout": "side_by_side", "active_pane": 1,
      "panes": [{ "pane": 0, "kind": "perspective", "camera": { … }, "view_mode": "unlit", "quality": "game", "show": { "grid": false } },
                { "pane": 1, "kind": "top", "camera": { … }, "view_mode": "lit", "quality": "editor", "show": {} }] } },
    "dirty": false, "read_only": false, "writes": 2, "error": null }
```

Check it worked: restart the editor on the project, `editor.open_level` the level, then `editor.viewport_layout {}`,
`editor.set_viewport { "pane": 1 }`, `editor.camera_ease {}` and `editor.bookmark { "action": "list" }` show the saved
layout, per-pane cameras, view modes, quality presets and show flags, and `editor.outliner_set { entity }` reports
`locked: true`. The restored per-pane records show in `editor.view_state {}`'s `panes` for the open level.

## Camera navigation (ADR-7755)

The viewport's pointer chords come from the navigation preset's chord table, then the invert options, then the camera
move, in one place (`camera_nav::apply_drag`). The toolbar's right end has the fly speed slider (steps 1-8: 0.75, 1.5,
3, 6, 12, 24, 48 and 96 m/s; the value is shown beside it), the **Orbit selection** toggle and the **Camera** menu
(field of view, near and far for the active perspective pane; zoom toward cursor; speed scales with distance; Invert;
Navigation preset; Move camera to selection; Move selection to camera). The `camera.*` preferences set the session
defaults (`camera.invert_orbit_x`, `camera.invert_orbit_y`, `camera.invert_pan_x`, `camera.invert_pan_y`,
`camera.invert_fly_y`, `camera.invert_wheel`, `camera.speed_with_distance`, `camera.orbit_selection`,
`camera.zoom_to_cursor`, `camera.navigation_preset`, `camera.near_clip`, `camera.far_clip`). None of it is a document
edit except Move selection to camera, which is one undo step.
The Camera menu's Move camera to selection and Move selection to camera act on the perspective camera only: with an
orthographic pane active they are disabled (that pane's stored eye pose is never shown; ADR-7797). They run the same
function as the palette commands and the agent methods, which also stops the camera's running eased move.

| Preset | Chords | View keys |
|---|---|---|
| `regia_default` | Alt+left orbit, middle pan, Alt+right dolly, right look and fly | 1 perspective, 2 top, 3 front, 4 side; Alt+2 bottom, Alt+3 back, Alt+4 opposite side |
| `three_button` | as default, plus Alt+Shift+left pans (the middle button's pan) | as default |
| `numpad` | as default | the number row by keypad position: 5 front, 8 top, 2 bottom, 6 side, 4 opposite side, 0 perspective; Alt turns each to the opposite view |

Ctrl+digit stores and Shift+digit recalls a bookmark in every preset. In an orthographic pane a view key turns the pane to
that view (it keeps its own camera). The wheel zooms toward the point under the pointer (`zoom_to_cursor`, default on)
in perspective and orthographic panes; while flying it changes the speed, and the slider shows the new step.

Keyboard: the palette commands `view.camera_to_selection`, `view.selection_to_camera`, `view.toggle_orbit_selection`,
`view.toggle_zoom_to_cursor`, `camera.speed_up`, `camera.speed_down` and `view.cycle_layout` (all rebindable; the first two
are also in the View menu).

`editor.set_viewport` takes (all optional, applied only when every one is valid) `invert` (an object of booleans:
`orbit_x`, `orbit_y`, `pan_x`, `pan_y`, `fly_y`, `wheel`), `speed` (m/s, 0.5 to 500), `speed_step` (1 to 8),
`speed_with_distance`, `orbit_selection`, `zoom_to_cursor`, `navigation_preset`, `fov` (degrees, 20 to 120), `near`
(m, 0.001 to 100) and `far` (m, 1 to 100000, at least ten times near), and returns them with `speed_step` beside the
display fields. When `pane` is omitted, `speed`, `speed_step`, `fov`, `near` and `far` target the perspective camera;
when `pane` (`0..=3`) is given, they target that pane's camera (ADR-14089). `layout` takes `single`, `quad`,
`side_by_side`, `stacked` or `one_large_two`.

```json
{ "method": "editor.set_viewport", "params": { "invert": { "orbit_y": true }, "orbit_selection": true, "speed_step": 6 } }
```

Check it worked: the result has `invert.orbit_y: true`, `orbit_selection: true`, `speed: 24.0`, `speed_step: 6`.

## `editor.camera_to_selection`

Move camera to selection: the perspective camera's eye goes to the primary selected entity's world position, looking
along its forward (-Z), so a selected camera or light is looked through. A selected scene camera also gives its vertical
field of view (clamped to 1..179 degrees), so the pane frames what that camera frames (KI-ED-013, ADR-10173); distance,
speed and clip planes stay, and any other entity keeps the pane's field of view. Any eased move stops. Returns
`{ from, camera }` (cameras with `speed`, `fov`, `near`, `far`). Check it worked: `camera.eye` equals the entity's world
translation, and on a camera `camera.fov` is its field of view in degrees.

## `editor.selection_to_camera`

Move selection to camera: the primary selected entity goes to the perspective camera's eye, facing where it looks (-Z
forward), keeping its scale; under a parent the local transform is solved so the world pose lands there. The rest of the
selection moves with it as one rigid group (KI-ED-013, ADR-10173): every other top-level selected entity takes the
primary's world move (the same turn about the primary's origin, then the same shift) and keeps its scale, and a selected
entity under a selected parent moves only with that parent. One undo step for the whole group. Returns
`{ entity, moved, translation, rotation, scale, undoable }` (`moved`: the top-level entities moved; the transform is the
primary's new local one). Check it worked: the distances between the moved entities are unchanged, and one
`editor.undo` puts them all back.

## `editor.viewport_layout`

One viewport's panes: `instance` (a viewport instance id, including 0; omit it for the main viewport), `preset`
(`single`, `side_by_side`, `stacked`, `one_large_two`, `quad`), `kinds` (per pane index, `null` keeps one: any pane,
including pane 0, may be `perspective`, `top`, `front`, `side`, `bottom`, `back` or `opposite_side`) and `active`
(0-3: focus that pane; must be visible in a multi-pane preset, else `bad_pane`). Each pane keeps its own camera, view
mode, quality preset and show flags (ADR-14089). An unknown `instance` is not found (`no viewport instance {id}`) and
changes nothing, including the main layout and every other instance (ADR-15815). Without params it reads the main
viewport. A read that names `instance` reports that instance's cameras: perspective pane 0 is that instance's own
camera, not the main viewport's. Returns `{ layout, active, panes: [{ index, kind }], pane_states: [{ index, kind, camera, view_mode, quality, show }] }`.

```json
{ "method": "editor.viewport_layout", "params": { "preset": "one_large_two", "kinds": [null, "top", "back"], "active": 1 } }
```

Check it worked: `panes` lists three panes with those kinds and `active` is `1`.

## Orthographic panes: depth fit and linked panes (ADR-14910)

An orthographic pane's clip range holds the whole level in depth: by default it covers the box of every mesh and every
placed entity, and with `camera.ortho_depth` = `selection` the selection's box (the level's when nothing is selected).
A level that fits inside the default ±2000 m slab keeps the default view; a deeper one stands the pane's eye farther back
and widens the near/far range, keeping the zoom on the pane's center plane. Rendering, overlays, the gizmo and picking
all read the fitted range, so an entity 6 km above the center draws and picks from the top view.

Dragging an orthographic pane is a grab pan: the world point under the pointer when the drag began stays under it at
any zoom. With **Link orthographic views** (`camera.link_ortho`, Preferences > Camera) on, panning or zooming one
orthographic pane moves the others: every pane takes the same zoom, and each takes the moved pane's center along the
screen axes the two share (the top view's X follows into the front view's X, its Z into the side view's Z), so the panes
stay in register. Both options are view state: nothing goes on the undo stack.

## `editor.ortho_panes`

Reads the main viewport's orthographic panes and sets the session's options. Params (all optional): `link` (boolean,
the session's `camera.link_ortho`), `depth_fit` (`level` or `selection`, the session's `camera.ortho_depth`), `pane`
(0-3, an orthographic pane; required with `pan` or `zoom`), `pan` (`{ from: [x, y], to: [x, y] }` pane pixels: a grab
pan, the world point under `from` ends under `to`), `zoom` (`{ factor, at?: [x, y] }`: multiplies the zoom distance,
below 1 zooms in, keeping the point under `at` in place) and `size` (`[width, height]` of the pane the pixels refer to,
default `[800, 600]`). With linking on, a pan or zoom moves the other orthographic panes too.

Returns `{ link, depth_fit, default_depth, level_bounds: { min, max } | null, moved: [pane], panes: [{ pane, kind,
target, distance, near, far, standoff, units_per_pixel }] }` (`near`/`far` are the fitted clip planes, measured from the
eye `standoff` meters behind the pane's center; `moved` lists the panes the call moved).

```json
{ "method": "editor.ortho_panes", "params": { "link": true, "pane": 1, "pan": { "from": [400, 300], "to": [500, 300] } } }
```

Check it worked: `moved` holds `1` and the other orthographic panes; the top pane's `target[0]` equals the front pane's
`target[0]`, and every pane's `distance` is the same. For the depth fit, a level with an entity at y = 5000 reports a top
pane whose `standoff - near` is past 5000.

## Pane display: view modes, quality, show flags, icons, exposure, screen percentage, badges (ADR-7770, ADR-14089)

Each viewport pane has its own display settings — including its **quality preset** (`quality`), **show flags** (`grid`,
`origin`, `icons`, `bounds`, `outline`, `proxies`, `stats`, `info`, `preview_light`, `audio`, `colliders`, `colliders_selected`,
`light_radii`, `navigation`, `paths`, `post_volumes`, `fog`, `lockstep`, `ai_bt`, `ai_state_tree`, `ai_goap`,
`ai_squad`, `ai_formation`, `ai_move_to`, `ai_blackboard`, `mesh_normals`, `mesh_tangents`, `mesh_vertices`,
`mesh_pivots`), **view mode**, **camera field of view** (`fov`), **icons**, **exposure**, **screen percentage**
and **level of detail** (`lod`) — set from the toolbar above the panes (the toolbar edits the focused pane) and
through `editor.set_viewport` with `pane` (0-3, default the active pane for display/quality/show and the perspective
pane for camera navigation fields). Two panes can show different view modes, quality presets and show flags at once,
and the per-pane state persists per level in `.regia/editor_view.ron` with NAV-02. The seven `ai_*` show flags are
stored per pane and sync the world-level `AiDebugDraw` overlay from the active pane.

- **View mode** (`view_mode`; keys Alt+1 to Alt+8 on the focused or hovered pane, except the digits the navigation
  preset turns views with: Alt+2, Alt+3 and Alt+4 under `regia_default`; ADR-8039): `lit`, `unlit`,
  `wireframe_only` (edges over flat dark surfaces, hidden edges stay hidden), `lit_wireframe` (edges over the
  lit picture; the renderer's `wireframe`), `lighting_only` (the light on a plain mid-gray surface),
  `light_complexity`, `overdraw`, and the buffer views under View ▸ Buffer views (`base_color` on Alt+8,
  `normals`, `roughness`, `metallic`, `ambient_occlusion`, `shadow_cascades`, `lod_color`, `motion_vectors`,
  `mip_level`, `material_id`, `uv_checker`, `texel_density`, `lightmap_density`, `lightmap_only`,
  `lightmap_invalid`, `image_light`, `image_light_occlusion`, `cloud_shadow_map`). The pane draws through the
  same pane request as `editor.capture_viewport { debug_view }`: a capture with `debug_view` draws what a
  pane in that mode shows, and a capture without it draws the pane's own mode.
- **Show ▸ Icons by kind** (`icon_filters: { lights, cameras, audio, decals, player_starts, match_rules,
  colliders, captures, volumes, nav, splines }`; `match_rules` is the team-tinted spawn points and objective
  gizmos of [Match rules in the editor](editor-match-rules.md); `splines` is the spline curves and the selected
  spline's handles), **icon size** (`icon_size`, 50-200 %; it also sizes the spline handles) and **opacity**
  (`icon_opacity`, 10-100 %). A kind that is off hides its icons and its always-on helpers (light radii, audio
  ranges, collider and trigger outlines, the navigation mesh, post volumes, capture boxes, splines).
- **Icon states** (`icon_states: { kind: "shown" | "xray" | "hidden" }`, ADR-14912): each kind has three
  states, chosen per kind in the same menu. **Shown** helpers are hidden where nearer scene geometry covers
  them (icons, player starts and objectives vanish whole when a surface in front covers their anchor; lines
  keep only their uncovered runs; the helper's own surface never hides it). **Through geometry** (`xray`)
  helpers draw over everything, on top of shown ones. **Hidden** draws nothing and is the same as
  `icon_filters: { kind: false }`; `icon_filters: { kind: true }` brings the kind back in its last shown or
  x-ray state. Every kind defaults to `xray` except `splines`, which default to `shown`. A pane without a
  depth picture (a CPU fallback with no id buffer) draws shown helpers whole.
- **Information** (`info`, bool, default false): the pane's lower-left corner shows the camera position
  (meters), yaw and pitch (degrees), the internal render resolution with its screen percentage, and the view
  kind and mode. The text is selectable (drag, then the platform copy shortcut) and its **Copy** button copies
  the whole block. `editor.viewport_info` returns the same fields.
- **Exposure** (`exposure`: `auto`, `fixed` with `exposure_ev` -4 to 20, `level_band`): Auto is the editor's
  deterministic studio EV (14.5) at editor quality and the level band's centre at the other presets; Fixed
  pins the EV you set; Level band pins the band's centre at every preset. `exposure_ev` alone selects fixed.
- **Scale** (`screen_percentage`, 25-200 %): the pane renders at that share of its pixels and the
  renderer's upscaler brings the picture to the pane size. The stats overlay and `editor.capture_viewport`'s
  `info.render_size` show the internal size.
- **Transform gizmo** (`gizmo_hidden`, bool, default false): hides the transform gizmo handles in this pane
  only (view state, never saved, never on the undo stack; palette command `gizmo.toggle_pane`). The pane
  shows a **Gizmo hidden** badge while set; keyboard transforms (`editor.modal_transform`) still run there.
- **Level of detail** (`lod`: `"auto"`, or a level index 0-7 as a string or integer; default `auto`; the
  toolbar's **LOD** menu): a fixed level draws every mesh that has a level-of-detail chain at that level in
  this pane (a chain with fewer levels draws its last one), so you can inspect a far level up close. The
  `lod_color` view mode colors those meshes with the forced level. In `auto` the editor panes draw full
  detail. Imported glTF level models (`MeshSource` and `editor.spawn_gltf_hierarchy`) automatically
  attach a generated `MeshLodChain` on parts that simplify to two or more levels (excluding lightmap
  receivers, which draw LOD 0 only); meshes that cannot simplify remain unaffected, and
  picking still tests the full mesh. View state: never saved, never on the undo stack. The pane shows an
  **LOD N forced** warning badge while set; clicking it returns the pane to automatic.

`editor.set_viewport` returns `pane`, `view_mode`, `icon_filters`, `icon_states`, `icon_size`, `icon_opacity`,
`info`, `exposure`, `exposure_ev` (null unless fixed), `screen_percentage`, `level_audio`, `level_doppler`,
`gizmo_hidden` and `lod` with the earlier fields. `editor.capture_viewport`'s
`info` also carries `view_mode`, `render_size`, `screen_percentage` and `exposure_ev` (the EV the frame is
pinned to, null when its own auto exposure runs).

```
editor.set_viewport { "pane": 0, "view_mode": "lighting_only", "exposure_ev": 11, "screen_percentage": 50 }
→ { …, "pane": 0, "view_mode": "lighting_only", "exposure": "fixed", "exposure_ev": 11.0, "screen_percentage": 50 }
```

### Badges

The viewport renders on change by default (ADR-10809): input, an agent request or a playing session draws, then
it keeps drawing for one second so temporal effects settle, and an untouched editor idles. While realtime is on
(`editor.set_viewport { "realtime": true }`, the toolbar's Realtime switch) a pane shows a **Realtime** badge
(click it to render on change again), a **Gizmo hidden** badge while `gizmo_hidden` is set (click it to show
the transform gizmo again), an **LOD N forced** badge while `lod` is not `auto` (click it to return to automatic),
a **Following** badge while the camera follows the selection, a **Rotation locked** warning while orbit and look
are off, an **FOV N°** badge while the perspective field of view differs from the default,
and a warning badge (`⚠ N changed`) when any of its settings differs from the default: view mode,
quality, exposure, screen percentage, show flags, icons, level of detail. The badge's menu resets one setting or all of them.
Every setting belongs to the pane (ADR-14089), so resetting quality or show flags affects only that pane.

## `editor.viewport_badges`

Params: `pane` (default the active pane), `reset` (`all` or a setting name), `restore_realtime` (bool: turn
realtime on), `show_gizmo` (bool: clear `gizmo_hidden` on that pane, the **Gizmo hidden** badge's click),
`stop_follow` (bool: the **Following** badge's click), `unlock_rotation` (bool: the **Rotation locked** badge's
click), `reset_fov` (bool: the field-of-view badge's click).
Returns `{ pane, realtime_off, gizmo_hidden, follow_selection, rotation_locked, lod, fov_deg, changed: [{ setting,
label }] }` after the resets (`lod` is the pane's level-of-detail setting, `"auto"` or the forced level;
`reset: "lod"` returns it to automatic); `realtime_off` is `true` in the default on-change mode; `fov_deg` is the
perspective field of view while it differs from the default, else `null`.

| Key | Meaning |
|---|---|
| `follow_selection` | The pane's camera follows the selection (**Following** badge) |
| `rotation_locked` | Orbit and look are off in the pane (**Rotation locked** warning badge) |
| `lod` | The pane's level of detail (`auto`, or the forced level) |
| `fov_deg` | The pane's field of view while it differs from the default (**FOV N°** badge), else `null` |

```
editor.viewport_badges { "reset": "view_mode" }
→ { "pane": 0, "realtime_off": true, "gizmo_hidden": false, "follow_selection": false, "rotation_locked": false, "lod": "auto", "fov_deg": null, "changed": [{ "setting": "screen_percentage", "label": "Screen percentage" }] }
```

Check it worked: the same call with no params lists what is still changed; `editor.set_viewport {}` shows the
reset values.

## Pane camera modes (ADR-14911)

Each pane has three camera modes. They are view state: off by default, never on the undo stack, never saved in
`.regia/editor_view.ron`.

- **Follow selection**: frame the selection (the F key, or `frame_selection`) twice in a row and the pane's camera
  keeps tracking the selection as it moves, in edit mode and during play. Any camera input in that pane (orbit,
  look, pan, zoom, fly keys, a 3D mouse, a bookmark or view preset) ends it. The pane shows a **Following** badge;
  clicking it stops following. The toolbar's Camera menu has the toggle, and the command palette has
  **Toggle follow selection in this pane**.
- **Lock view rotation**: orbit and look do nothing in the pane, and view presets are skipped; pan, zoom and framing
  still work. The pane shows a **Rotation locked** warning badge; clicking it unlocks. The Camera menu has the
  toggle, and the palette has **Toggle view rotation lock in this pane**.
- **Field of view keys**: the palette commands **Narrow**, **Widen** and **Reset the field of view in this pane**
  step the focused pane's perspective field of view by 5° within 20°-120° (reset: 60°). They have no default key;
  bind them in the keyboard shortcuts settings. While the field of view differs from the default the pane shows a
  **FOV N°** badge; clicking it resets.

## `editor.pane_camera_mode`

Params: `pane` (default the active pane), `follow_selection` (bool), `rotation_locked` (bool), `fov` (`narrow`,
`widen`, `reset`, or degrees 20-120), `frame_selection` (bool: frame the selection as the F key does and count it
toward follow), `nav_input` (bool: count as camera input, ending follow). Returns `{ pane, follow_selection,
rotation_locked, framings, fov_deg }` after the changes.

| Key | Meaning |
|---|---|
| `pane` | The pane index (0-3) |
| `follow_selection` | Whether the camera follows the selection |
| `rotation_locked` | Whether orbit and look are off |
| `framings` | Framings in a row since the last camera input (2 turns follow on) |
| `fov_deg` | The perspective field of view in degrees, `null` on an orthographic pane |

```
editor.pane_camera_mode { "frame_selection": true }
editor.pane_camera_mode { "frame_selection": true }
→ { "pane": 0, "follow_selection": true, "rotation_locked": false, "framings": 2, "fov_deg": 60.0 }
```

Errors: `pane_fov_orthographic` when `fov` targets an orthographic pane.

Check it worked: `editor.viewport_badges {}` reports `follow_selection`, `rotation_locked` and `fov_deg`, and
`editor.capture_viewport` shows the badges.

## `editor.viewport_info`

Params: `pane` (0-3, default the active pane). Read only. Returns `{ pane, shown, view, position, yaw_deg,
pitch_deg, render_size, screen_percentage, view_mode, text }`: `shown` is the pane's `info` show flag;
`position` is the camera eye in meters; `yaw_deg` and `pitch_deg` are the eye's orbit angles around its look-at
point (the camera's own yaw and pitch on a perspective pane); `render_size` is `[width, height]` of the last
frame the pane drew (null before the first); `text` is the overlay's text, as the Copy button copies it. A
`pane` that is not an integer in 0-3 is `invalid_params`.

```
editor.set_viewport { "pane": 0, "info": true }
editor.viewport_info { "pane": 0 }
→ { "pane": 0, "shown": true, "view": "perspective", "position": [5.3, 4.5, 7.0], "yaw_deg": 34.4, "pitch_deg": 25.8, "render_size": [1280, 720], "screen_percentage": 100, "view_mode": "lit", "text": "Position 5.30, 4.50, 7.00 m\nYaw 34.4°  Pitch 25.8°\nResolution 1280 x 720 (100%)\nView perspective · lit" }
```

Check it worked: `editor.capture_viewport { "pane": 0 }` shows the block in the lower-left corner;
`editor.set_viewport { "icon_states": { "lights": "shown" } }` followed by a capture shows light icons behind
walls gone and those in the open still drawn.

## Level audio from a pane's camera (ADR-12904)

The toolbar's **Audio** menu (on the active pane) has **Hear level audio from this pane** and **Doppler**; they
are also `editor.set_viewport { pane, level_audio, level_doppler }` (booleans, both off by default). They are
view state like the other pane settings: never on the undo stack, never saved with the level.

While a shown pane has `level_audio` on and nothing is playing, the level's sound emitters (every `AudioEmitter`
with `autoplay`) play on the editor's audio output, heard from that pane's camera. The pane heard from is the
active pane when its toggle is on, else the first shown pane with it on. The perspective pane listens at its eye;
an orthographic pane listens at the center of its view, facing into it.

- **Sound**: the emitter's sound, else its `sound_name` (the level's sounds, else the project file of that name),
  else the first variation of its cue. A looping emitter loops; a one-shot plays once each time the toggle turns
  on.
- **Spatialization** is the game's: distance gain, pan, cone and air absorption. An emitter past its
  `max_distance` is silent, and at most 32 of the nearest play.
- **Doppler** (`level_doppler`): the camera's motion and each emitter's motion over the frame shift the pitch by
  the emitter's own `doppler_factor`, as in the game. A jump faster than the sequencer's cut speed (a camera
  snap, a dropped gizmo) counts as no motion.
- **Occlusion** (an emitter's `occlusion`): the solid colliders between the camera and the emitter muffle and
  quieten it with the level's occlusion tuning, through the same collider mirror as the timeline's sound
  preview. The emitter's own body and its parents never occlude it.

Play stops every level voice, and so does turning the toggle off.

## `editor.level_audio`

Params: `clock` (`frame`, the default: every editor frame advances the level audio; or `manual`: only `step`
does, for repeatable checks), `step` (seconds, 0-1: advance now, then report). Read-only.

Returns `{ pane, doppler, clock, listener: { position, forward, velocity }, voices, started, stopped, emitters }`.
`pane` is null while nothing plays. Each entry of `emitters` is `{ entity, name, sound, position, distance,
volume_db, gain, pan, pitch, doppler, velocity, occlusion, cutoff_hz, playing, error }`, nearest first. `pitch` is
the emitter's pitch times the Doppler ratio `doppler`. `error` is null for a playing emitter, else one of
`no_sound`, `unknown_sound`, `unknown_cue`, `empty_cue`, `out_of_range`, `voice_limit` or `played` (a one-shot
that has finished).

```
editor.set_viewport { "pane": 0, "level_audio": true, "level_doppler": true }
editor.level_audio { "clock": "manual", "step": 0.1 }
→ { "pane": 0, "doppler": true, "clock": "manual", "voices": 1,
    "emitters": [{ "name": "Fountain", "sound": "water.ogg", "pan": 0.42, "pitch": 1.0, "occlusion": 0.0, "playing": true, … }], … }
```

Check it worked: move the camera (`editor.focus`, `editor.view_preset`) and call `editor.level_audio { "step": 0.1 }`.
`listener`, `pan` and `gain` follow the camera, and with Doppler on, `pitch` rises while the camera closes on the
emitter. Call `editor.level_audio { "clock": "frame" }` to hand the clock back to the editor.

## Hide in the editor and isolate (ADR-7770)

H hides the selection in the editor only, Alt+H shows everything hidden that way, Shift+H isolates the selection
(hides every other entity that is not under or above a selected one) and pressing it again shows them. The
editor-only hide is per user: it is kept in `.regia/editor_view.ron` per level (`hidden`, and the isolate's
share in `isolated`), it never changes the level file, never adds an undo step and never marks the level
unsaved. Hidden entities (and their children) do not draw and cannot be picked or box-selected. The Outliner eye
stays the saved visibility; an entity hidden in the editor only shows a dimmed eye. The keys are the commands
`view.hide_selection`, `view.unhide_all` and `view.isolate`, so a user shortcut can replace them.

## `editor.hide`

Params: `entities` (entity ids, default the selection), `hidden` (default true), `editor_only` (default true;
false sets the saved visibility instead, the Outliner eye, one undo step each), `all` (with `hidden: false`:
show every editor-only hidden entity and end an isolate). Returns `{ changed, editor_hidden: [entity],
isolating }`.

```
editor.hide { "entities": [4294967301] }
→ { "changed": 1, "editor_hidden": [4294967301], "isolating": false }
```

## `editor.isolate`

Params: `on` (true starts, false ends; absent toggles). Returns `{ changed, isolating, hidden }` (`hidden`:
how many entities the isolate hid).

Check it worked: `editor.pick` at the hidden entity's pixel returns another entity or none, `editor.view_state`
lists its guid under `hidden`, and `editor.history` shows no new entry.

## Error codes

| Code | Method | Meaning |
|---|---|---|
| `vertex_snap_no_entity` | `editor.vertex_snap` | No `entity` and no selection |
| `vertex_snap_no_transform` | `editor.vertex_snap` | The entity has no `Transform` |
| `vertex_snap_bad_parent` | `editor.vertex_snap` | The entity's parent has a zero scale |
| `drop_no_selection` | `editor.drop_to_floor` | No `entities` and no selection |
| `drop_no_surface` | `editor.drop_to_floor` | Nothing below any of them, or none can move |
| `collider_missing` | `editor.collider_handles`, `editor.collider_handle_drag` | The entity has no `Collider` |
| `collider_handle_unknown` | `editor.collider_handle_drag` | This shape has no such handle |
| `collider_feed_owned` | `editor.collider_handle_drag` | The DCC feed owns the entity |
| `volume_missing` | `editor.volume_handles`, `editor.volume_handle_drag` | The entity has no supported box volume component |
| `volume_kind_unknown` | `editor.volume_handles`, `editor.volume_handle_drag` | `kind` is not one of the supported volume kinds |
| `volume_handle_unknown` | `editor.volume_handle_drag` | `handle` is not one of `extent_x+` .. `extent_z-` |
| `volume_feed_owned` | `editor.volume_handle_drag` | The DCC feed owns the entity |
| `world_settings_no_level` | `editor.world_settings_set` | No level is open |
| `world_settings_bad_value` | `editor.world_settings_set` | A value does not read as its type or is out of range |
| `world_settings_unknown_field` | `editor.world_settings_set` | Not a field of `LevelSettings`, or a number its type cannot hold |
| `log_link_missing` | `editor.log_open_link` | The text has no link at `index` |
| `log_link_outside_project` | `editor.log_open_link` | The path leaves the project |
| `open_in_editor_no_code_editor` | `editor.log_open_link` | No code editor is configured |
| `pref_owner_only` | `editor.prefs_set` | The preference names a program the editor runs |
| `menu_unknown_path` | `editor.menu_invoke` | No such menu item (`F0002`) |
| `menu_nothing_selected` | `editor.menu_invoke` | The item needs a selection (`F0002`) |
| `menu_clipboard_empty` | `editor.menu_invoke` | Paste with nothing copied (`F0003`) |
| `menu_no_recent` | `editor.menu_invoke` | `File/Recent/<n>` names no entry (`F0003`) |
| `menu_failed` | `editor.menu_invoke` | The item ran and failed (`F0001`) |
| `view_state_no_project` | `editor.view_state` | The editor has no project |
| `view_state_parse` | `editor.view_state` (`error.code`) | `.regia/editor_view.ron` does not parse; it is not overwritten |
| `view_state_newer` | `editor.view_state` (`error.code`) | The file is from a newer editor; it is not overwritten |
| `view_state_io` | `editor.view_state` (`error.code`) | The file could not be read or written |
| `ortho_pane_perspective` | `editor.ortho_panes` | `pane` names a perspective pane |
| `ortho_depth_fit_unknown` | `editor.ortho_panes` | `depth_fit` is not `level` or `selection` |

## Reference space, select tool, pivots, snap steps, surface snap (ADR-7756)

Code: `regia_editor::viewport` (the gizmo block and toolbar), `viewport_ops` (spaces, pivots, steps, the fixed-step rotate)
and `surface_tools` (surface snap). Keys in the active viewport pane, each a palette command (`editor.keymap_bind` moves
it):

| Command | Key | Does |
|---|---|---|
| `gizmo.select` | Q | The select tool: no gizmo; a click picks and a drag box-selects, so a drag on the selection never moves it |
| `gizmo.translate`, `gizmo.rotate`, `gizmo.scale` | W, E, R | The gizmo tools, unchanged |
| `gizmo.cycle_tool` | Space | The next transform tool: translate, rotate, scale (the select tool steps to translate) |
| `gizmo.modal_translate`, `gizmo.modal_rotate`, `gizmo.modal_scale` | Shift+W, Shift+E, Shift+R | Move, rotate or scale the selection from the pointer with no handle grabbed; X, Y, Z constrain, digits type the amount, Enter or a click confirms, Esc or a right click cancels ([`editor.modal_transform`](gizmo-drag-session.md#editormodal_transform)) |
| `gizmo.toggle_pane` | (none) | Show or hide the transform gizmo in the active pane; a hidden one shows a "Gizmo hidden" badge |
| `gizmo.toggle_space` | Ctrl+Backtick | The next reference space: world, local, parent, view |
| `gizmo.pivot_offset` | P (held) | While the rotate or scale gizmo shows, it becomes a handle on the pivot: a drag moves the pivot (no edit, no undo step). The offset belongs to the selection and lapses when it changes. Run from the palette, it clears the offset |
| `gizmo.rotate_step`, `gizmo.rotate_step_back` | U, Shift+U | Turns the selection by the angle step about the world up axis through the pivot, one undo step a press |
| `gizmo.toggle_snap` | | Flips the Snap toggle |
| `placement.toggle_surface_snap`, `placement.toggle_surface_align` | | Flip surface snap and its normal alignment |
| `placement.toggle_surface_rest` | | Flips keeping the resting offset while surface snap is on |

The toolbar has **Space** (World, Local, Parent, View), **Pivot** (now with Bounds center), the **Snap** toggle and the
**Grid**, **Angle** and **Scale** step menus beside it: presets (grid 0.01 to 100 m in powers of two and tens; angle 5, 10,
15, 30, 45, 90 degrees; scale 0.01 to 1) and a typed custom value. The steps are saved to the project's
`.regia/viewport_snap.ron` (per-user view state, not a content format) and read back when the project opens again.
**Tools** has *Surface snap while dragging*, *Align to surface while snapping* and the offset along the normal.

The spaces: **World** is the world axes; **Local** the active entity's own axes; **Parent** its parent's axes (the world's
for a root); **View** the camera's right, up and back. A scale always runs along the entity's own axes in Parent and View.
The gizmo is drawn at the selection's world pivot, so a child of a moved parent shows it where the child is.

**Bounds center** turns and scales about the center of the world box around the selection's meshes (the box of their
origins when none draws a mesh). **Surface snap**: while translating, the pivot goes to the mesh or terrain under the pointer
(the moving entities left out), lifted by the offset along the surface normal; with align on, the active entity's up turns
onto the normal by the shortest arc. A drag is one undo step. Vertex snap (V) wins while it finds a vertex.

The rotate gizmo's outermost ring turns about the camera's view direction.

### `editor.set_gizmo`

Also takes `space` (`world`, `local`, `parent`, `view`) and `mode` `select`; returns `{ mode, snap, space }`.

### `editor.set_tool`

Reads or sets the viewport tool: `tool` = `select`, `translate`, `rotate`, `scale` or `combined`; `cycle: true` steps
translate, rotate, scale as Space does (not with `tool`; `select` and `combined` step to `translate`). Returns
`{ tool, gizmo }` (`gizmo` false for `select`).

`combined` shows the move, rotate and scale handles at once (ADR-14914): the axis arrows, the three axis rings, and
the scale handles. The handle you grab picks the operation, and the drag is one undo step like any other gizmo
drag. The camera-facing ring is left out so the uniform scale handle stays reachable. The combined tool has no
default key, so it never takes Q (select); the `gizmo.combined` command runs it, from the palette or a binding in
the keymap. `editor.set_gizmo { mode: "combined" }` sets the same tool.

```json
{ "method": "editor.set_tool", "params": { "tool": "combined" } }
```

Check it worked: the result is `{ "tool": "combined", "gizmo": true }`, and `editor.capture_viewport` with an entity
selected shows the rotate ring and the axis lines together (the capture draws the move and scale tools as axis lines
alike).

```json
{ "method": "editor.set_tool", "params": { "tool": "select" } }
```

### `editor.set_pivot_mode` (ADR-7756 additions)

`mode` also takes `bounds`. `offset` `[x, y, z]` sets the current selection's temporary pivot offset (world meters; null
or `[0, 0, 0]` clears it). Returns `{ mode, offset }` (the offset that applies to the current selection).

### `editor.set_snap` (ADR-7756 additions)

The same call the toolbar's step menus make. A step change is saved to `.regia/viewport_snap.ron` of the open project;
the result gains `saved` (that path, or null with no project open).

### `editor.gizmo_drag` (ADR-7756 additions)

`space` gives the axes of `translate` and `rotate_deg`: `world`, `local` (the active entity's), `parent` (the default,
the behavior before the parameter) or `view` (the perspective camera's). Without `space`, and with `world` or `local`,
`scale` stays along each entity's own axes. With `space: "parent"` or `"view"` it runs along that space's axes
(KI-ED-014, ADR-10173), as the viewport gizmo's scale handles in those spaces do: the offsets from the pivot scale along
those axes, and each entity's own scale grows by how much each of its own axes stretches (exact for an entity aligned
with the space; a turned one takes the closest scale without shear, which a transform cannot hold). A selection whose
members have different parents moves by one world step: each member takes the active entity's step converted into its
own parent's space, and the median and active pivots measure members under other parents in one space. With pivot
`individual` and a temporary pivot offset, each member turns and scales about its own origin plus the offset.

```json
{ "method": "editor.gizmo_drag", "params": { "translate": [2, 0, 0], "space": "local" } }
```

Check it worked: an entity turned 90 degrees about Z moves 2 m along world +Y; `{ "scale": [2, 1, 1], "space": "parent" }`
on a root entity turned 90 degrees about Y doubles its own Z scale (its own Z is the world's X).

### `editor.rotate_step`

Turns the selection by the snap angle step about the world up axis through the pivot, one undo step. `back: true` turns
the other way. Returns `{ moved: [{ entity, translation, rotation }], degrees, pivot }`.

### `editor.placement_options` (ADR-7756 additions)

`surface_snap`, `surface_align`, `surface_rest` (booleans) and `surface_offset` (meters along the normal); all four are in
the result.

### Error codes (ADR-7756)

| Code | Method | Meaning |
|---|---|---|
| `gizmo_space_unknown` | `editor.set_gizmo`, `editor.gizmo_drag` | `space` is not world, local, parent or view |
| `tool_unknown` | `editor.set_tool` | `tool` is not select, translate, rotate, scale or combined |
| `pivot_offset_no_selection` | `editor.set_pivot_mode` | An `offset` with nothing selected |
| `snap_step_invalid` | (the toolbar's log) | A step that is not a number above zero |
| `snap_steps_io` | `editor.set_snap` | `.regia/viewport_snap.ron` could not be written (the steps are set anyway) |
| `nothing_selected` | `editor.camera_to_selection`, `editor.selection_to_camera` | Nothing is selected (ADR-7755) |
| `no_transform` | `editor.camera_to_selection`, `editor.selection_to_camera` | The primary selection has no `Transform` |
| `singular_parent` | `editor.selection_to_camera` | The entity's parent has a zero scale axis |
| `bad_clip` | `editor.set_viewport`, `editor.viewport_instance_set` | `near`/`far` out of range, or far under ten times near; nothing changes |
| `bad_speed` | `editor.set_viewport` | `speed` outside 0.5..500 or `speed_step` outside 1..8 |
| `bad_fov` | `editor.set_viewport` | `fov` outside 20..120 degrees |
| `bad_preset` | `editor.set_viewport` | Unknown `navigation_preset` |
| `bad_layout` | `editor.viewport_layout` | Unknown `preset` |
| `bad_view` | `editor.viewport_layout` | Unknown view name |
| `bad_pane` | `editor.viewport_layout` | `active` is outside 0..=3 or names a hidden pane in the active multi-pane preset |

## Pilot, look through, camera preview, screenshots and guides

ADR-7768 (spec addendum § 3.6-3.8). Code: `regia_editor::viewport_pilot`, `camera_preview`, `screenshot`, and
`overlays::ViewportGuides`. View state (never saved, never on the undo stack) except a pilot's moves, which are one
undo step per session.

**Every pane (ADR-14929).** Pilot, look through and the camera preview work in any perspective pane of the main
viewport or of a viewport instance, each pane with its own session. The toolbar's **Camera** menu, Ctrl+Shift+L and the
palette's `view.pilot`, `view.eject`, `view.look_through_next` and `view.editor_camera` act on the focused pane (the
active pane of the viewport holding keyboard focus). Eject restores that pane only. One pilot runs at a time: piloting
in one pane ejects a pilot running in another, while look-through sessions in other panes keep running. An
orthographic pane cannot pilot or look through: its Camera menu greys those rows out, and a session ends when its pane
turns orthographic. The camera preview inset draws in the focused pane.

**Pilot.** With an entity selected (a camera, a light or anything with a `Transform`), **Pilot selection**
(Ctrl+Shift+L, the palette command `view.pilot`, the toolbar's **Camera** menu) locks the editor camera to it: the
camera jumps to the entity's position and facing (its −Z), and from then on flying, panning, dollying and the SpaceMouse
move the entity by exactly the camera's motion; the look drags turn it in place. The pane shows "Piloting <name>" with
an **Eject** button (also Ctrl+Shift+L again, `view.eject`). Eject leaves the camera where it is. For a scene camera the
view uses its vertical field of view ("exact framing"). Ctrl+Shift+P stays the palette's key, so pilot uses
Ctrl+Shift+L; `editor.keymap_bind { id: "view.pilot" }` moves it.

**Camera menu.** The viewport toolbar's **Camera: <name>** menu lists every scene camera with a search field. Each row
looks through that camera (the editor camera takes its pose and field of view every frame and nothing is edited) or
pilots it. **Editor camera** returns to the pose saved when looking through began. The palette's
`view.look_through_next` and `view.editor_camera` walk the same list from the keyboard.

**Camera preview.** While the primary selection is a scene camera, the perspective pane shows an inset of its view
(game look, its pose and field of view) in the bottom-right corner. Sizes: off, small, medium (default), large
(the preference `viewport.camera_preview`). It is
one more small render through its own renderer, at most once per frame, and none while no camera is selected
(`requests` counts them).

**Screenshot.** File ▸ Screenshot… (`file.screenshot`) opens a dialog: a multiplier of the addressed pane's pixel
size (1x to 8x) or an explicit size (16 to 16384 a side), editor helpers on or off, a file name. `editor.screenshot`
takes `instance` (a viewport instance id; omit it for the main viewport) and `pane_index` (0 to 3, including an
orthographic pane 0). `pane` is still `[width, height]` pixels the multiplier applies to, not a pane index. Each drawn
pane keeps its own size. An instance that was never drawn and is not published is not found
(`no viewport instance {id}`) and takes no shot. An unnoted main pane 0 uses the dialog's perspective-pane size, else
1280×720; any other unnoted pane is 1280×720 (ADR-15815). The PNG goes to the
project's `Saved/Screenshots` folder, written atomically, and a toast offers **Open folder**. The window's close
button (or Esc, when no stitch is running) and the toast's **Dismiss** are `editor.screenshot { close: true }` (alone):
it closes the window and the toast without taking a shot and answers `{ closed }` (false when neither showed). One
render covers a size that fits the device's texture limit. A larger size inside 16..=16384 is stitched from tiles on a
worker (ADR-8378). The live viewport keeps drawing. The result includes `tiles` and `multiple` (`multiple` is true when
`tiles` is greater than 1). `editor.capture_viewport` uses the same stitch and returns `tiles` and `multiple` too.
File > Screenshot renders **Lit**, regardless of the pane's diagnostic view mode.

A hook opts into a tiled capture by implementing `capture_snapshot` (an owned `Send` copy of the state its draw needs)
and `capture_name` (lowercase ascii, digits and `_`). Engine hooks already do. If any active hook returns no snapshot,
the capture is refused before it starts (`screenshot_hook_snapshot`). The message names every such hook. A capture
does not omit a hook. The dialog shows `tile N of M` while a stitch runs. **Cancel** or Esc sets the cancel flag and
leaves the dialog open (`screenshot_cancelled` if the worker stops). Esc with no stitch running closes the dialog.

The stitch draws what the pane draws: editor proxy cubes (when Show ▸ Proxies is on), the sky backdrop, the studio
exposure of a pane with no post settings, the orthographic fog clear and the color-vision filter. The id pass runs per
tile through a crop of the full view, so the helpers painted after a stitch get the stitched id buffer and the
selection outline shows (ADR-12776). The stitch still does not copy terrain grass or impostors or sculpt preview meshes.
Each tile renders as a still (no bloom, auto exposure, anti-aliasing or screen-space passes), so the fair comparison
for a stitch is the same path run as one window: `screenshot::render_stitched` with a tile at least the image size.
The test `a_tiled_screenshot_matches_one_window_with_proxies_sky_and_outline` holds the interior mean difference at
0.5 or less and the seam band at 3 or less. `screenshot_needs_tiles` stays in the protocol and is not returned for a
size inside 16..=16384.

**Guides.** The Camera menu's **Rule of thirds**, **Center cross**, **Safe areas** (action 93 %, title 90 %) and a
**Letterbox** aspect (2.39:1, 1.85:1, 16:9, 4:3, 1:1, 9:16) draw over the perspective pane; the thirds, cross and safe
boxes sit inside the letterboxed picture.

| Method | Params | Result |
|---|---|---|
| `editor.pilot` | `entity` (id, or null to eject), `fly` `{ forward, right, up, seconds, steps }`, `instance`, `pane` | `{ mode, entity, name, eye, fov_deg, pane: { instance, pane } }` |
| `editor.cameras` | `query` | `{ cameras: [{ entity, name, fov_deg, viewing }], session, sessions }` (`session`: the main viewport's pane 0; `sessions`: every pane's running session) |
| `editor.look_through` | `entity` (camera id, or null for the editor camera), `instance`, `pane` | `{ mode, entity, name, eye, fov_deg, pane: { instance, pane } }` |
| `editor.camera_preview` | `size` (`off`, `small`, `medium`, `large`) | `{ size, camera, requests, pane }` (`pane`: the pane the inset last drew in, or null) |
| `editor.screenshot` | `multiplier`, or `width` + `height` (or `size: [w, h]`), `pane` (`[width, height]` pixels), `instance`, `pane_index` (0 to 3), `helpers`, `name`; or `close: true` alone | `{ path, width, height, tiles, multiple, helpers, pixels_per_point }` (`pixels_per_point`: the window's scale, 2 on a Retina display, where the pane size is in pixels; `null` headless; ADR-10152); `{ closed }` with `close` |
| `editor.set_viewport` | `guides` `{ thirds, center, safe_areas, letterbox }` | adds `guides` |

Example: pilot a light 10 steps forward, eject, check the history.

```json
{"method": "editor.pilot", "params": {"entity": 4294967310}}
{"method": "editor.pilot", "params": {"fly": {"forward": 1, "seconds": 0.05, "steps": 10}}}
{"method": "editor.pilot", "params": {"entity": null}}
{"method": "editor.history", "params": {}}
```

`instance` is a viewport instance id from `editor.viewport_instances` (omitted or null: the main viewport) and `pane`
its pane index 0 to 3 (default 0). Example: look through a camera in the main viewport's second pane, then return that
pane alone to its editor camera.

```json
{"method": "editor.look_through", "params": {"entity": 4294967301, "pane": 1}}
{"method": "editor.cameras", "params": {}}
{"method": "editor.look_through", "params": {"entity": null, "pane": 1}}
```

| Code | Method | Meaning |
|---|---|---|
| `pilot_not_found` | `editor.pilot`, `editor.look_through` | No such entity |
| `pilot_no_transform` | `editor.pilot`, `editor.look_through` | The entity has no `Transform` |
| `pilot_in_play` | `editor.pilot` | A play world: pilot edits the level |
| `pilot_not_active` | `editor.pilot` | `fly` with no pilot session running |
| `pilot_no_selection` | `view.pilot` (status line) | Nothing selected to pilot |
| `look_through_not_camera` | `editor.look_through` | The entity is not a scene camera |
| `pilot_no_pane` | `editor.pilot`, `editor.look_through` | No such viewport instance, or `pane` outside 0..=3 |
| `pilot_pane_not_perspective` | `editor.pilot`, `editor.look_through` | The pane shows an orthographic view |
| `camera_preview_bad_size` | `editor.camera_preview` | Not off, small, medium or large |
| `screenshot_bad_multiplier` | `editor.screenshot` | Multiplier outside 1..=8 |
| `screenshot_bad_size` | `editor.screenshot` | A side outside 16..=16384 |
| `screenshot_bad_name` | `editor.screenshot` | Not a plain file name |
| `screenshot_no_project` | `editor.screenshot` | No project is open |
| `screenshot_needs_tiles` | `editor.screenshot`, `editor.capture_viewport` | Historical. A size inside 16..=16384 is tiled instead of returning this |
| `screenshot_hook_snapshot` | `editor.screenshot`, `editor.capture_viewport` | An active hook has no `capture_snapshot`. The message names each hook. Implement `capture_snapshot` and `capture_name` |
| `screenshot_cancelled` | `editor.screenshot`, `editor.capture_viewport` | The capture was cancelled before it finished |
| `screenshot_render_failed` | `editor.screenshot` | No picture (no adapter) |
| `screenshot_write_failed` | `editor.screenshot` | The file could not be written |

## Selection and placement tools

ADR-7769. Code: `regia_editor::selection` (regions, select similar, the selection root), `pick_stack`, `measure_tool`,
`content` (the drop ghost), `overlays` (hover and ghost drawing), `viewport_agent` (`editor.lasso_select`). The user's
view is [Viewport](../user-guide/editor-guide/viewport.md).

### Keys and clicks

| Command | Key | Does |
|---|---|---|
| `selection.lasso` | L (held at the drag start) | The left drag draws a freehand lasso instead of a box. Run from the palette, every drag is a lasso until run again |
| (modifiers) | Shift / Ctrl+Shift / Ctrl | At the release of a box or lasso, and on a click: add, subtract, toggle. No modifier replaces |
| `selection.pick_stack` | Alt+click (no chord of its own) | Lists every entity under the cursor, nearest first, with its kind icon. Up and Down move, Enter picks, Escape closes. From the palette it opens under the pointer of the active pane |
| `selection.similar_kind`, `_components`, `_asset`, `_layer` | none | **Edit ▸ Select ▸ …**: replace the selection with every level entity similar to a selected one |
| `selection.toggle_root` | none | Marks the selection as selection roots (or unmarks them). Also the Outliner row menu's **Selection root** |
| `viewport.measure` | M | Measure mode: drag for a distance, click for the angle at the second point, hold V (`gizmo.vertex_snap`) to snap each point to a vertex, Escape leaves |

A selection root is the saved component `regia_editor::selection::EditorSelectionRoot`: a viewport click on a
descendant selects the nearest marked ancestor; Ctrl+click picks the descendant itself. The hover pre-highlight is a
thin outline at half the selection token's strength around what a click would select; it reads the id buffer the pane
already has (no extra read) and shows only while no drag, button or content drag is active. A content drag over a pane
shows a wire box of the asset's bounds where a release would place it; nothing is spawned until the release.

### Methods

| Method | Does |
|---|---|
| `editor.box_select { ..., mode }` | `mode` now also takes `subtract` |
| `editor.lasso_select { points, width?, height?, view?, mode?, select_mode?, occluded?, cpu? }` | Selects the entities inside the polygon (even-odd rule). `points` is `[[x, y], ...]`, 3 or more. `select_mode`, `occluded` and `cpu` work as for `editor.box_select` ([Box select modes](box-select-modes.md)). Answers `{ entities, mode, selection, method, select_mode, enclose, occluded }`. Without a GPU adapter it selects by projected bounds (`method: "cpu"`) |
| `editor.select_similar { by? }` | `by` `kind` (default; the declared kind, else the role, every light type one kind, greybox shapes and models are meshes), `components` (the same component set, editor markers ignored), `asset` (a shared mesh, material, sound or prefab), `layer` (a shared layer; entities in no layer match each other). Locked, hidden and model part entities are skipped. Answers `{ by, entities }` |
| `editor.pick_stack { x, y, width?, height?, view?, select?, mode?, cpu? }` | The Alt+click list: `{ entities: [{ entity, name, distance, kind, glyph }], method, selected }`. `select` picks a row like Enter does |
| `editor.selection_root { entity, set?, probe? }` | Reads or sets the marker (one undo step). `probe`: `click_selects` is what a plain click on that entity selects |
| `editor.drop_preview { path, x?, y?, width?, height?, view?, place? }` | Where a drag of `path` over the pixel would place it: `{ places, ghost: { translation, rotation, scale, bounds_min, bounds_max } }`. `place: true` drops it there (one undo step) |
| `editor.measure { a?, b?, c?, active? }` | Distance `a` to `b` in level units (metres) and, with `c`, the angle at `b` in degrees. Shows it in the viewport. No points: reads the tool. `active: false` leaves measure mode |

### Example

```json
{ "method": "editor.lasso_select", "params": { "points": [[40, 100], [150, 60], [190, 120], [150, 180]], "mode": "add" } }
{ "method": "editor.pick_stack", "params": { "x": 160, "y": 120, "select": 1 } }
{ "method": "editor.measure", "params": { "a": [0, 0, 0], "b": [3, 0, 0], "c": [3, 0, 4] } }
```

The last answers `distance` 3, `angle_deg` 90.

### Error codes

| Code | Method | Meaning |
|---|---|---|
| `nothing_selected` | `editor.select_similar` | Nothing is selected to compare with |
| `no_entity` | `editor.selection_root` | No such entity |
| `drop_no_project` | `editor.drop_preview` | `place` with no project open |
| `drop_no_level` | `editor.drop_preview` | `place` with no level open |

Tests: `selection::tests` (lasso fill, region modes, select similar, selection root), `overlays::hover_tests`,
`pick_stack::tests`, `measure_tool::tests`, `content::tests::a_drag_shows_a_ghost_at_the_final_placement_and_spawns_only_on_release`,
the viewport rig tests `alt_click_lists_the_stack_and_the_keyboard_picks_a_row`,
`a_click_on_a_child_selects_its_selection_root_and_ctrl_picks_the_child`,
`m_enters_measure_mode_a_drag_and_a_click_measure_and_escape_leaves` and `the_hover_highlight_adds_no_id_buffer_request`,
`tests/viewport_render.rs` `a_lasso_over_two_of_three_cubes_selects_those_and_subtract_removes_one` (lavapipe) and
`tests/headless_editor` `select_similar_pick_stack_selection_root_and_measure_answer_over_the_protocol`.
| `viewport_badge_unknown_setting` | `editor.viewport_badges` | `reset` names no setting |
| `pane_fov_orthographic` | `editor.pane_camera_mode` | `fov` targets an orthographic pane |
| `hide_no_entity` | `editor.hide` | An id in `entities` names no entity |
| `isolate_empty_selection` | `editor.isolate`, Shift+H | Nothing is selected to isolate |

## Viewport overlays (ADR-8199)

The viewport has six independently placed groups: **Transform**, **Snap**,
**Camera**, **View / Show**, **Tools**, and **Select**. Drag a group's grip within
the active pane, or use **Overlays → group → Layout** from the keyboard. Tab
reaches the menus, Enter opens or activates them, and arrow keys edit sliders.
Layout offers collapse to an icon menu, vertical orientation, docking to any edge,
normalized horizontal/vertical position, and reset. A collapsed icon has an
accessible name and opens all the group's controls. The persistent **Overlays**
menu also exposes every group, even if groups overlap or the pane is small.
Select provides **Box** and **Lasso**, using the existing selection shape.

The groups draw above their pane and below every dialog, tool window and floating
dock window, also after a click on a group (ADR-16355). The menus a group opens
draw above all of them.

`editor.viewport_overlays` requires `edit_scene` permission. A read method cannot change state, and this call saves per-user overlay layout and presets. It does not edit scene entities. It is available in the
editor; runtime-only hosts return `editor_not_running`. Parameters:

| Parameter | Meaning |
|---|---|
| `action` | `get` (default), `set`, `reset`, `preset_save`, `preset_apply`, `preset_delete` |
| `pane` | View kind: `perspective` (default), `top`, `front`, `side`, `bottom`, `back`, `opposite_side` |
| `group` | For layout `set`, or a single-group `reset`: `transform`, `snap`, `camera`, `view_show`, `tools`, `select` |
| `dock` | For `set`: `top`, `bottom`, `left`, `right`, `floating` |
| `position` | For `set`: finite normalized `[x,y]` in `0..1`; along a dock edge or inside the pane when floating |
| `collapsed` | For `set`: boolean; leaves a named icon menu |
| `vertical` | For `set`: boolean; arranges the group's controls vertically |
| `name` | Required by preset operations: trimmed, 1–64 UTF-8 bytes, no control characters; up to 32 per view kind |
| `selection` | For `set`: `box` or `lasso`, session-only; not part of presets |

Default top-edge groups at `[0,0]` pack into rows; a nonzero position places a
group independently along its edge.

A reply contains `pane`, `groups` (each group's `dock`, `position`, `collapsed`,
`vertical`), sorted `presets` names, and `selection`. Unknown parameters and invalid
values are refused before any mutation. Preset save replaces an existing name;
apply restores the entire layout for that view kind. Reset restores a group or the
current kind's layout; it keeps valid presets. Explicit reset recovers malformed
overlay preferences by replacing that invalid overlay preference with defaults.

```json
{"action":"set","pane":"perspective","group":"snap","dock":"left","vertical":true,"collapsed":true}
{"action":"preset_save","name":"Left snap"}
{"action":"preset_apply","name":"Left snap"}
```

Layouts and presets are per user, shared by main and instance viewports of the
same view kind. They use the extensible `viewport.overlays` text preference in
`editor_prefs.ron`; no project or frozen view-state fields change. The existing
preferences writer saves atomically; its diagnostics report write failures.
Changing overlays never resizes the rendered pane, dirties a scene or adds undo.
Colors use the current egui theme; sizes scale with `appearance.ui_scale`.

| Error code | Meaning / recovery |
|---|---|
| `editor_not_running` | Connect to an editor host. |
| `viewport_overlay_invalid` | Invalid action, fields, value, name, or preset capacity; use the bounds above. |
| `viewport_overlay_preset_missing` | No preset with that name for the requested view kind. |
| `viewport_overlay_read_only` | Preferences are from a newer editor; that file is preserved. |
| `viewport_overlay_saved_invalid` | Saved overlay preferences are invalid or exceed 256 KiB; explicit reset recovers them. |

Acceptance: `cargo test -p regia_editor --test viewport_overlays`; dispatcher
coverage: `viewport_overlays_dispatch_presets_and_reject_invalid_edits_atomically`
in `agent_parity_shell`.

## Go to position (ADR-12771)

The palette command **Go to position…** (`view.go_to_position`, bindable in the keymap) opens a
small form: **X**, **Y**, **Z** and an optional **Distance**, filled with the active pane's current
target. Enter or **Go** moves the active pane's camera so it looks at that world position from its
current direction, at the typed distance when one is given; Escape or **Cancel** closes the form. A
field that is not a number keeps the form open with the reason in it. The move is instant, stops any
eased camera move of that pane, and is view state: nothing goes on the undo stack.

**`editor.go_to_position {position, distance?, pane?}`** does the same: `position` is `[x, y, z]`,
`distance` the camera's distance from it (0.01 to 1 000 000; kept when left out), `pane` the main
viewport's pane index 0-3 (the active pane when left out; pane 0 is the perspective pane and moves
the world camera). It returns `{pane, view, target, distance, eye}`.

```text
editor.go_to_position {"position": [120.0, 4.5, -36.0], "distance": 12.0}
```

Errors are JSON-RPC `-32602` (invalid params) with the code in `data.code`:

| Code | Meaning |
|---|---|
| `bad_position` | `position` is not three finite numbers. |
| `bad_distance` | `distance` is not a number from 0.01 to 1 000 000. |
| `bad_pane` | `pane` is not a pane index from 0 to 3. |

Acceptance: `cargo test -p regia_editor --test zoom_goto_reset nav14`; dispatcher coverage: the
`go_to_position.*` arms of `every_panel_action_runs_headless` in `agent_parity_shell`.

## Reset transform (ADR-12771)

The palette commands **Reset position** (`transform.reset_position`), **Reset rotation**
(`transform.reset_rotation`) and **Reset scale** (`transform.reset_scale`) set that part of every
top-level selected entity's own transform to identity, in its parent's space: position (0, 0, 0),
no rotation, scale (1, 1, 1). A child selected together with an ancestor follows the ancestor and
is not reset itself; locked entities are skipped. Each command is one undo step for the whole
selection and never merges with the step before it. The commands have no default key: bind them
in **Edit ▸ Preferences… ▸ Keymap**, or with F2 on the command's palette row.

**`editor.reset_transform {part}`** does the same; `part` is `"position"`, `"rotation"` or
`"scale"`. It returns `{part, entities, undoable: true}`, `entities` being the ids written.

```text
editor.select {"entities": [4294967301, 4294967302]}
editor.reset_transform {"part": "rotation"}
editor.undo {}                           # both rotations come back in one step
```

Errors are JSON-RPC `-32602` (invalid params) with the code in `data.code`:

| Code | Meaning |
|---|---|
| `bad_part` | `part` is not `position`, `rotation` or `scale`. |
| `nothing_selected` | Nothing is selected. |
| `no_transform` | No top-level selected entity has an unlocked transform. |

Acceptance: `cargo test -p regia_editor --test zoom_goto_reset giz03`.

## Snap extras, vertex snap modes, slide to contact

### Snap switches and the grid ladder

The toolbar's **Snap** toggle is the master switch. Under it each tool has its own switch: **Grid** for translation,
**Angle** for rotation, **Scale** for scaling (all on by default). A drag snaps only when the master switch and that
tool's switch are both on; Ctrl held inverts the master switch for the drag. While a scale drag snaps, the scale handle
shows the scale step next to the pivot. The per-tool switches, **Power-of-two grid steps** and the **Halve** and
**Double** buttons are in the **Snap options** button (▾) at the end of the Snap group. Each step menu shows its step
only ("0.5 m", "15°", "×0.25"); its hover text names it ("Grid: 0.5 m"). A step menu whose snapping is off shows its
step dimmed, and its hover text adds "(off)" (ADR-14059).

The grid step moves along a ladder: with **Power-of-two grid steps** on, the rungs are powers of two (…, 0.25, 0.5, 1,
2, 4, … meters) and turning it on rounds the current step to the nearest one; with it off, the rungs are the decimal
steps of the Grid menu. Ctrl+] and Ctrl+[ (`gizmo.grid_step_double`, `gizmo.grid_step_halve`) move one rung up or down.
The steps are saved to `.regia/viewport_snap.ron` of the open project like any step change; the switches and the
power-of-two choice are session state and never touch the undo stack.

`editor.set_snap` takes the same controls: `grid_snap`, `angle_snap`, `scale_snap`, `power_of_two` (booleans) and
`grid_step` (`"double"` or `"halve"`). The result gains `grid_snap`, `angle_snap`, `scale_snap` and `power_of_two`.

```json
{ "method": "editor.set_snap", "params": { "power_of_two": true, "grid_step": "double" } }
```

Check it worked: from a 1 m step, `power_of_two: true` then `grid_step: "double"` reads back `distance: 2`.

### Vertex snap modes

**Tools ▸ Vertex snap: vertex to vertex** (`gizmo.vertex_snap_mode` cycles it) picks what lands on the target vertex:

- **Pivot to vertex** (the default): the selection's pivot goes onto the target vertex.
- **Vertex to vertex**: the selection vertex nearest the target lands on it, and the whole selection moves rigidly by
  that offset. The offset is measured from the drag's pivot, so a temporary pivot offset gives the same move.

**Tools ▸ Vertex snap on collision shapes** (`gizmo.toggle_vertex_snap_colliders`) also counts the corners of collision
shapes: other entities' shapes become targets within the snap radius, and the selection's own shapes become source
points. While snapping, the viewport draws the target's candidate vertices as dots, a ring on the chosen target and a
smaller ring on the chosen source vertex.

`editor.vertex_snap` gains `mode` (`"pivot"` or `"vertex"`, default the placement option) and `colliders` (boolean,
default the placement option). The result gains `mode`, `source` (the selection point that lands on the target; the
pivot in pivot mode), `collider` (true when the target is a collision-shape vertex) and `candidates` (the target's
vertices, world space). `editor.placement_options` reads and sets `vertex_mode` (`"pivot"`, `"vertex"`) and
`vertex_colliders`; both are session state, off the undo stack.

```json
{ "method": "editor.vertex_snap", "params": { "x": 320, "y": 240, "mode": "vertex", "colliders": true } }
```

Check it worked: `translation` minus the old translation equals `position` minus `source`.

### `editor.slide_to_contact`

Moves the top-level entities together along a world direction until the first of their collision shapes (their mesh
vertices when they have none) touches a drawn mesh or terrain, as one undo step. The moved subtrees are not surfaces for
each other, and a collision shape with no mesh is not a surface. Surfaces met almost edge-on are passed by. Params:
`entities` (default the selection), `direction` `[x, y, z]` (default the direction of the last translate drag),
`max_distance` (meters, default 1000).

**Tools ▸ Slide to contact** and the palette's `selection.slide_to_contact` slide the selection along the last translate
drag, or along the view direction when there has been none.

```json
{ "method": "editor.slide_to_contact", "params": { "direction": [1, 0, 0] } }
```

Returns `{ moved: [{ entity, translation }], distance, direction, contact, undoable }`; `contact` is the entity of the
surface touched (the terrain's entity for terrain). Check it worked: a 1 m box 5 m from a wall face slides 4 m, and
one `editor.undo` puts it back.

### Error codes (snap extras)

Errors are JSON-RPC `-32602` (invalid params) with the code in `data.code`:

| Code | Method | Meaning |
|---|---|---|
| `grid_step_unknown` | `editor.set_snap` | `grid_step` is not `double` or `halve` |
| `vertex_snap_mode_unknown` | `editor.vertex_snap`, `editor.placement_options` | `mode` or `vertex_mode` is not `pivot` or `vertex` |
| `slide_no_selection` | `editor.slide_to_contact` | No `entities` and no selection, or none of them has a `Transform` |
| `slide_bad_direction` | `editor.slide_to_contact` | `direction` is not three numbers, is zero or not finite, or is left out with no translate drag to take it from |
| `slide_no_contact` | `editor.slide_to_contact` | No surface within `max_distance` along the direction; nothing moves |

Acceptance: `cargo test -p regia_editor --lib giz_11 giz_12 giz_20` and
`cargo test -p regia_editor --test viewport_tools giz_11`.

## Physics placement: settle and separate

For set dressing: drop props and let them come to rest, or push props that overlap apart. Both work on collision
shapes, never on drawn meshes, and both are one undo step. **Tools ▸ Settle** and **Tools ▸ Separate overlaps** (palette:
`selection.settle`, `selection.separate`) run them on the selection.

Neither one runs physics on the scene. Settle copies the solid colliders into a temporary physics world, steps that
world and writes the final transforms back; nothing outside the named props moves.

### `editor.placement_settle`

Drops the props under the project's gravity until each has been slower than `rest_speed` for 15 steps in a row (a
quarter of a second). They land on every other solid collider in the scene (sensors are left out, and other dynamic
bodies hold still), on terrain within 64 m of a prop, and on each other. Params: `entities` (default the selection; a
child of another named entity moves with it), `max_steps` (60 steps are one second; 1 to 6000, default 1200),
`rest_speed` (m/s and rad/s, above 0 and at most 10, default 0.02).

```json
{ "method": "editor.placement_settle", "params": { "entities": [4294967297, 4294967298], "max_steps": 1200 } }
```

Returns `{ moved: [{ entity, before, after }], steps, settled }`. `before` and `after` are local transforms
(`{ translation, rotation, scale }`); the scale never changes. A prop whose pose did not change at all is left out of
`moved`. Check it worked: `settled` is true, and one `editor.undo` restores every prop exactly.

- The same scene and the same call give the same bits on one platform. The order of `entities` does not matter.
- A prop with a triangle-mesh collider falls as the convex hull of that mesh. A height field cannot be a prop.
- The call returns when the props are at rest, so a large `max_steps` on props that never rest holds the editor for that
  long. Every solid collider in the scene is copied for each call, also the distant ones.
- A prop with nothing below it falls until the step limit: put a floor under it first.

### `editor.placement_separate`

Pushes the named props apart along the shortest way out of each overlap, without turning them, and repeats until none
overlap (at most 256 passes). Each of a pair moves half the way. Only overlaps between the named props count: a prop that
sinks into the floor stays there, so run settle afterwards. Params: `entities` (default the selection).

```json
{ "method": "editor.placement_separate", "params": { "entities": [4294967297, 4294967298] } }
```

Returns `{ moved: [{ entity, before, after }], iterations, separated }`. `separated: false` means that some props still
overlap at the pass limit; the moves made so far are kept, and calling it again continues from there. Check it worked:
`separated` is true and every `after.rotation` equals `before.rotation`.

### Keep the resting offset while dragging

With surface snap on, a translate drag puts the pivot on the surface under the pointer. **Tools ▸ Keep the resting offset
while snapping** (`placement.toggle_surface_rest`, `editor.placement_options { "surface_rest": true }`) keeps the height
and the turn that the entity had against the surface below it when the drag started, so a crate that rests on a table
still rests on its base when it is dragged onto a slope. It takes the place of *Align to surface while snapping*. With no
surface below the entity at the start, the drag snaps as usual. `editor.surface_snap_stroke` takes the same choice as
[`rest`](mesh-brush.md#editorsurface_snap_stroke).

### Error codes (physics placement)

The code is in `data.code`. The scene is unchanged after each of them.

| Code | Method | Meaning |
|---|---|---|
| `placement_no_entities` | both | No `entities` and no selection, or none of them has a `Transform` |
| `placement_no_collider` | both | A named prop has no solid collision shape; `data.entities` lists them |
| `placement_not_settled` | `editor.placement_settle` | Something still moved at `max_steps`. `data.moved`, `data.steps` and `data.settled` (false) hold the poses reached, in the result's form; raise `max_steps` or `rest_speed`, or apply those poses yourself |

Acceptance: `cargo test -p regia_editor --lib placement_settle`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.camera_ease
editor.camera_preview
editor.cameras
editor.camera_to_selection
editor.collider_handles {"entity": 4294967301}
editor.drop_preview {"path": "<path>", "x": 0.0, "y": 1.0}
editor.isolate
editor.log_links
editor.log_open_link {"text": "<text>", "index": 0.0}
editor.look_through {"entity": 4294967301}
editor.menu_invoke {"path": "<path>"}
editor.outliner_set {"entity": 4294967301}
editor.placement_options
editor.placement_separate {"entities": [4294967301, 4294967302]}
editor.placement_settle {"entities": [4294967301]}
editor.rotate_step
editor.screenshot
editor.selection_root {"entity": 4294967301}
editor.selection_to_camera
editor.select_similar
editor.set_pivot_mode {"mode": "median"}
editor.set_snap {"distance": 5.0, "scale": 1.0}
editor.world_settings_get
editor.world_settings_panel
```

### Responsive overlay controls and floating windows (ADR-13202)

A control group wider than its active pane folds into its named overflow button.
Tab reaches names such as **View / Show overflow** and **Snap overflow**;
Enter/Space opens the vertical, scrollable menu containing the same controls.
Widening the pane restores inline controls without changing saved layout settings.
The existing `editor.viewport_overlays` get/set/reset operations still describe
the persistent layout; overflow is a presentation choice. The **Overlays** menu
also keeps every group reachable, including explicitly collapsed groups.
`editor.set_viewport`, `editor.set_snap`, and the other controls' existing methods
apply equally to inline and overflow presentation.

A floating editor window covers the pane's overlay controls for paint and pointer
input. An overlay inside a floated viewport stays with that pane's layer. Popup
menus use the normal menu layer. Check this through `editor.a11y_tree` and the
headless egui regression tests in `viewport_overlays` without re-blessing images.

Saved project snap steps load before the viewport's gizmo runs, even while the
Snap group is folded or the toolbar is hidden. Opening an overflow menu is not
required to activate those saved values.
