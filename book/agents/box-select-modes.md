# Box select modes, keyboard box select, invert and descendants

The viewport's box and lasso selections follow two settings in **Preferences ▸ Viewport** (ADR-13223):

| Key | Values | Default | What it does |
|---|---|---|---|
| `viewport.box_select_mode` | `touching`, `enclosed`, `direction` | `touching` | `touching` selects what the region touches. `enclosed` selects only what lies wholly inside it. `direction` decides per drag: a drag to the right encloses, a drag to the left touches (a lasso uses the direction of its first move of 4 px or more). |
| `viewport.box_select_occluded` | `true`, `false` | `false` | Also select objects hidden behind others, judged by their projected bounds. |

Read and write them with `editor.prefs_get` / `editor.prefs_set` ([Editor preferences](editor-preferences.md)).
A viewport drag, the keyboard box, `editor.box_select` and `editor.lasso_select` all follow the same rules, and all
four leave locked entities out.

## How a region decides

- **Touching** selects every entity with a visible id-buffer pixel inside the region. With include occluded on, it
  also selects every entity whose footprint touches the region.
- **Enclosed** needs the entity's footprint wholly inside the region. Every corner of its bounding box must be in
  front of the camera and on the pane. With include occluded off, the entity must also have a visible pixel inside the
  region. An entity with visible pixels but no footprint encloses when all of its pixels are inside.

The footprint is the convex hull of the eight projected corners of the entity's bounding box (a unit proxy cube for
an entity without a mesh), filled at pixel centers.

## Agent methods

| Method | What it does |
|---|---|
| `editor.box_select { x0, y0, x1, y1, width?, height?, view?, mode?, select_mode?, occluded?, cpu? }` | A rectangle in pane pixels. `mode` is `set` / `add` / `subtract` / `toggle`. `select_mode` (`touching` / `enclosed` / `direction`) and `occluded` override the preferences for this call. With `cpu: true`, or when no GPU adapter is available, it selects by footprints alone; that path cannot see what is in front, so it always includes hidden-behind objects. |
| `editor.lasso_select { points, width?, height?, view?, mode?, select_mode?, occluded?, cpu? }` | The same rules for a freehand polygon (`points` is `[[x, y], ...]`, 3 or more, even-odd fill). |
| `editor.keyboard_box { action? }` | `start` arms the keyboard box select (the same as the `selection.keyboard_box` command), `cancel` drops it, `state` (the default) reads it. |
| `editor.select_invert` | Selects every entity of the open level that was not selected. Hidden, locked, editor-internal and part entities stay out. |
| `editor.select_descendants` | Adds every descendant of the selected entities and keeps the primary selection. Hidden, locked and part entities stay out. |

Results:

- `editor.box_select` and `editor.lasso_select` answer `{ entities: [{entity, name}], mode, selection, method: "cpu" | "gpu", select_mode, enclose, occluded }`.
  `enclose` is the rule that applied (for `direction`, the drag's own direction decided it).
- `editor.keyboard_box` answers `{ active, claimed, anchor, cursor, select_mode, occluded }`. `claimed` turns true
  once the active pane has taken the box. `anchor` and `cursor` are pane points, and `anchor` is null until Space.
- `editor.select_invert` answers `{ entities, selection }`. `editor.select_descendants` answers `{ added, selection }`.

Errors:

| Code | Reason | When |
|---|---|---|
| `F0002` | (none) | An unknown `select_mode`, an `occluded` that is not a boolean, or an unknown `action`. |
| `F0002` | `nothing_selected` | `editor.select_descendants` with nothing selected. |

None of these methods is an undo step: they change the selection only.

## Keyboard box select

Run **Edit ▸ Select ▸ Box select with the keyboard** (or `selection.keyboard_box` from the Command Palette, or
`editor.keyboard_box { action: "start" }`). The active viewport pane takes focus and shows a crosshair at its
center. Then:

| Key | Effect |
|---|---|
| Arrows | Move the cursor (half a control height per press) |
| Space | Set the anchor where the cursor is |
| Arrows (after Space) | Extend the box from the anchor |
| Enter | Select what the box holds: no modifier replaces, Shift adds, Ctrl+Shift removes, Ctrl toggles (Cmd on macOS) |
| Escape | Cancel and keep focus on the pane |

While the box runs, the pane's screen-reader name lists these keys, and the arrows do not move focus. The box is
drawn with the theme's selection outline color.

```json
{ "method": "editor.keyboard_box", "params": { "action": "start" } }
{ "method": "editor.box_select", "params": { "x0": 40, "y0": 40, "x1": 220, "y1": 160, "select_mode": "enclosed", "cpu": true } }
{ "method": "editor.select_invert", "params": {} }
```

## Tests

- `cargo test -p regia_editor --test box_select_modes`: `box_select_mode_preference_drives_box_and_lasso`,
  `include_occluded_selects_objects_behind_others`, `invert_selection_honours_hidden_and_locked`,
  `select_descendants_adds_the_subtree`, `select_menu_and_palette_list_invert_descendants_and_keyboard_box`.
- `cargo test -p regia_editor --lib region_select` (footprints, hull, pixel regions) and
  `cargo test -p regia_editor --lib keyboard_box_select_anchors_extends_and_confirms_with_modifiers`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.select_descendants
```
