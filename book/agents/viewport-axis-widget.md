# Axis widget and keypad camera steps

ADR-12769. Code: `regia_editor::axis_widget` (the widget), `regia_editor::pane_view` (the view changes and the agent
methods), `regia_editor::camera_nav` (the keypad tables and the preference). Related:
[Viewport tools](viewport-tools.md) (camera navigation, view keys), [Independent viewports](viewports.md),
[Editor preferences](editor-preferences.md).

Every change on this page is view state: none adds an undo step or dirties the level.

## The axis widget

Each 3D pane draws a small disc in its top-right corner (when the pane is at least 128 points wide and tall; not in game
view or while playing possessed). It shows the pane camera's world axes in the theme's axis colors (`gizmo_x`, `gizmo_y`,
`gizmo_z`): the positive end of each axis is a filled disc with its letter, the negative end an outlined disc. Ends nearer
the viewer are drawn over the ones behind.

| Input | Does |
|---|---|
| Click an axis end | Turns the pane to the orthographic view looking from that end toward the center: +X side, −X opposite side, +Y top, −Y bottom, +Z front, −Z back |
| Click the same end again | When the pane already shows that end's view, the end faces the viewer at the center; a click on the ring around the center gives the opposite view |
| Click the center | Toggles perspective and orthographic. Orthographic snaps to the axis view nearest the camera's direction; perspective looks the same way from the pane's target and distance |
| Drag the disc | Orbits the camera as an orbit drag in the pane does (an orthographic pane turns perspective first) |

The center is drawn square in an orthographic pane and round in a perspective one.

### Keyboard

The widget is one focus stop per pane (Tab reaches it after its pane). While it has focus:

| Key | Does |
|---|---|
| Right, Down | Highlight the next part: the center, then +X, −X, +Y, −Y, +Z, −Z (wrapping) |
| Left, Up | Highlight the previous part |
| Home | Highlight the center |
| Enter, Space | Click the highlighted part |

The accessible name says the pane and what a click on the highlighted part does, for example "Axis widget, pane 1: +X
axis: side view" or "Axis widget, pane 1: center: switch to orthographic".

## Keypad camera steps

| Command | Keypad key | Does |
|---|---|---|
| `view.orbit_left` | 1 | Orbits the active pane's camera 15° left about its target |
| `view.orbit_right` | 3 | 15° right |
| `view.orbit_up` | 7 | 15° up (the pitch stops short of straight down) |
| `view.orbit_down` | 9 | 15° down |
| `view.turn_around` | Alt+1, Alt+3 | Turns 180° about the target; an orthographic pane turns to the opposite view |
| `view.toggle_projection` | Alt+0 | Toggles perspective and orthographic, as the widget's center does |

Each is a Command Palette command (category View), so `editor.keymap_bind` can give it any key. The keypad keys belong to
the `numpad` navigation preset's layout, beside its view keys (8 top, 2 bottom, 6 side, 4 opposite side, 5 front,
0 perspective; Alt for the opposite view). A digit typed on a physical numeric keypad always follows this layout; the
number row follows it under the `numpad` preset, or with the `camera.top_row_as_keypad` preference on, whatever the
preset. With the preference on, Alt+0 to Alt+6 and Alt+8 on the number row are the keypad's keys (Alt+7 stays view mode 7).

## `editor.pane_view`

Reads or sets one viewport pane's view. Params (all optional; at most one of the four changes):

| Param | Type | Does |
|---|---|---|
| `instance` | integer | Independent viewport instance id (`editor.viewport_instances`; omit for the main viewport; `0` is a real instance) |
| `pane` | integer 0-3 | The pane (default the active one) |
| `view` | string | Turns to `perspective`, `top`, `front`, `side`, `bottom`, `back` or `opposite_side` |
| `end` | string | Clicks an axis end: `+x`, `-x`, `+y`, `-y`, `+z`, `-z` (a bare `x` is `+x`) |
| `projection` | string | `perspective`, `orthographic` or `toggle` |
| `orbit` | [yaw, pitch] | Orbits by these degrees, as a drag on the widget |

```json
{ "method": "editor.pane_view", "params": { "pane": 0, "end": "+y" } }
```

Returns `{ pane, active, view, projection, target, distance, forward, yaw, pitch, axes }`. `yaw` and `pitch` (radians)
are `null` in an orthographic pane. `axes` lists the six ends back to front as `{ end, offset: [x, y], depth }`: the
offset is the end's direction on screen (x right, y down, length 1 when the axis lies in the screen plane), depth is
positive toward the viewer. Check it worked: `view` is the view you asked for, and a second `end` call with the same
end returns the opposite view.

Errors (`invalid_params`, `data.code`): `bad_pane`, `bad_view`, `bad_end`, `bad_projection`, `bad_orbit`,
`conflicting_params` (more than one change), `wrong_type`, and not-found (`no viewport instance {id}`) for an
unknown `instance`.

## `editor.camera_step`

Runs one keypad step on a pane. Params: `step` (required: `orbit_left`, `orbit_right`, `orbit_up`, `orbit_down`,
`turn_around`, `toggle_projection`), `instance` (optional viewport instance id; omit for the main viewport),
`pane` (default the active one).

```json
{ "method": "editor.camera_step", "params": { "step": "turn_around" } }
```

Returns the `editor.pane_view` result with `step` added. Errors: `bad_step`, `bad_pane`, `wrong_type`, and
not-found (`no viewport instance {id}`) for an unknown `instance`.

## Notes

- Pane 0 can go orthographic through the widget, the steps, `editor.pane_view`, `editor.camera_step` and
  `editor.viewport_layout` (`kinds`), on the main viewport or any independent viewport named by `instance`. An
  unknown instance is not found (`no viewport instance {id}`) and changes nothing (ADR-15815).
- A change stops the pane's running eased move (a view key's or `editor.view_preset`'s), so the move does not undo it.
