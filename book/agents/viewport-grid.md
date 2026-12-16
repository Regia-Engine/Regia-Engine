# Adaptive viewport grid

ADR-13190. Code: `regia_editor::grid_display` (`GridDisplay`, `GridPlane`, `GridSpec`, `GridLayout`,
`viewport_grid`), `regia_editor::overlays::paint_grid_spec`, `regia_editor::views::ShowFlags::origin`. The flags of the
other Show menu entries are on [Viewport Show flags and the navigation preview](viewport-flags.md); the snap steps are on
[Viewport tools](viewport-tools.md) (`editor.set_snap`).

## What the grid draws

The grid is built from the translation snap step `s` (Snap ▸ Grid, `editor.set_snap { distance }`) and the major interval
`N`. Level `k` has cells of `s · N^k`, so every line lies on a snap position at every zoom, whether snapping is on or off.
A snap step that is not a positive number draws as 1.

- **Finest level.** The first level whose cell is at least 4 pixels wide where the grid plane is closest to the eye. Three
  levels are drawn from there: the finest in the theme's minor grid color, the two coarser ones in the major grid color.
  A finer level leaves out the lines a coarser level draws.
- **Fade.** Each line pixel's strength comes from the on-screen size of its cell at that pixel's depth (gone at 4 pixels,
  full from 12 pixels) and from its distance to the level's edge (each level reaches 20 cells either side of the camera
  target, fading over the last 30 %). Far, dense lines fade out before they turn into noise.
- **Exact colors.** The viewport picture and captures turn the strength into a 4×4 ordered dither: every painted pixel
  is the exact theme color, so `measure.grid_pixels` of `editor.capture_viewport` keeps counting them. The live egui
  path (a pane without a rendered picture) multiplies the color's alpha instead.
- **Plane.** The perspective pane's grid lies on the chosen plane through the world origin: `xz` (ground, default), `xy`
  (front) or `yz` (side). The orthographic panes keep the plane facing them, through the camera target.
- **Hidden behind geometry** as before: a pixel is painted only where nothing nearer was drawn.

## World origin marker

**Show ▸ World origin** (`ShowFlags::origin`, off by default) draws three 40-pixel arms from the world origin along +X,
+Y and +Z in the gizmo axis colors. It has its own flag: it shows with the grid off, and hiding the grid does not hide it.
Game view hides it.

## Show ▸ Grid settings

The submenu under the Grid entry holds the **Plane** radio buttons and the **Major line every** value (2 to 64 cells).
These are view state: they are not saved with the level or the project and are not undo steps.

## `editor.viewport_grid`

```json
{ "method": "editor.viewport_grid", "params": { "plane": "xy", "major_every": 5, "origin": true } }
```

| Param | Type | Meaning |
|---|---|---|
| `plane` | string | `xz`, `xy` or `yz` (case-insensitive). |
| `major_every` | number | Integer 2..=64: cells per major cell. |
| `origin` | boolean | The world-origin marker's show flag. |
| `view` | string | The pane whose levels are reported: `perspective` (default), `top`, `front`, `side`. |
| `width`, `height` | number | Pane size in pixels for the reported levels (default 320 × 240, clamped to at least 64). |

Every parameter is optional; no parameters reads the state. Every value is checked before anything changes.

`origin` is a per-pane show flag ([Viewport Show flags and the navigation preview](viewport-flags.md), ADR-14089). It edits
the active pane, the pane Show ▸ World origin edits, when `view` is omitted, and the first pane of that view kind
otherwise; the reply's `origin` and `grid` are that pane's. The flag is saved per level in `.regia/editor_view.ron`;
`plane` and `major_every` last for the session only.

Result: `{ plane, major_every, origin, grid, snap_step, view, minor_step, major_step, levels }`.

| Key | Meaning |
|---|---|
| `plane`, `major_every`, `origin` | The settings after the call. |
| `grid` | The pane's Show ▸ Grid flag and the View ▸ Grid switch together (set the flag with `editor.set_viewport { grid }`). |
| `snap_step` | The base step the grid uses (the translation snap step, or 1). |
| `view` | The pane kind the levels were computed for. |
| `minor_step` | The finest drawn cell at the pane's current camera, world units. |
| `major_step` | The next level's cell. |
| `levels` | Every drawn level's cell, finest first. |

### Errors

All refusals are `invalid_params` (`-32602`) and change nothing:

| Message | Cause |
|---|---|
| `` `plane` must be xz, xy or yz, got … `` | Unknown plane name or not a string. |
| `` `major_every` must be an integer in 2..=64, got … `` | Out of range, negative or not an integer. |
| `` `origin` must be a boolean `` | `origin` is not `true` or `false`. |
| `` unknown view `…` (perspective, top, front, side) `` | Unknown `view`. |

## Limits

- The plane and major interval are not saved between sessions (no project or level format holds them yet).
- The plane setting applies to the perspective pane; the orthographic panes always face their own plane.
