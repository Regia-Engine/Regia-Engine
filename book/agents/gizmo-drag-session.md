# Transform drag sessions

Use `editor.gizmo_drag_session` to preview a level viewport transform and commit it or cancel it.
The method applies the viewport's axis and plane rules around the current selection pivot. It runs
as one request and requires `edit_scene` permission.

## `editor.gizmo_drag_session`

| Parameter | Meaning |
|---|---|
| `mode` | Required. `translate`, `rotate`, or `scale`. |
| `entities` | Entity IDs. Defaults to the current selection. Children of selected roots follow their parents. |
| `active` | Active entity ID. Defaults to the selection's primary entity. |
| `space` | Starting `world` or `local` basis. Defaults to `world`. |
| `constraints` | Up to 32 successive `{ axis, plane? }` chords. `axis` is `x`, `y`, or `z`. `plane: true` keeps the two axes perpendicular to it. Repeating a chord toggles between world and the active entity's starting local axes. |
| `motion` | Three numbers in the final basis, in meters, rotation-vector degrees, or scale factors minus one. The constraint masks the excluded components. Defaults to zero. |
| `amount` | Exact meters, degrees, or a positive scale factor. A single axis uses its positive direction. A plane uses the permitted direction from `motion`, or the earliest allowed axis in X/Y/Z order. Scale applies the factor on every allowed axis. |
| `cancel` | When true, return the preview and restore the original scene and selection after applying it. Defaults to false. |
| `duplicate` | When true, duplicate the selected roots and preview the transform on the copies, as with Alt-drag. Defaults to false. |
| `stamps` | Up to 32 `[x, y, z]` motions, in the units of `motion`. At each one the dragged copies stay where they are and the drag continues with new copies, as an **Alt** tap does during an Alt-drag. Requires `duplicate: true`. The final `motion` or `amount` then moves the last copies. |
| `snap` | When true, round `motion` and each stamp to the gizmo's snap steps (distance, angle, or scale), as a drag with snapping on does. `amount` is never rounded. Defaults to false. |

```json
{ "method": "editor.gizmo_drag_session", "params": { "mode": "translate", "constraints": [{ "axis": "x" }, { "axis": "x" }], "amount": 2, "cancel": true } }
```

Lay a row of copies 1, 2 and 3 m along X in one undo step:

```json
{ "method": "editor.gizmo_drag_session", "params": { "mode": "translate", "duplicate": true, "stamps": [[1, 0, 0], [2, 0, 0]], "motion": [3, 0, 0] } }
```

The result has `canceled`, `committed`, and `preview`. Each `preview` row has `entity`, `translation`,
`rotation` (quaternion XYZW), and `scale` in the entity's parent space. `constraint` reports the
final `{ axis, plane, space }` or `null`. On a canceled duplicate, the preview IDs identify the
removed copies. `left` lists the copies each stamp left in place, in stamp order; they are not in
`preview`, which holds the last copies. A committed change or duplicate adds one undo entry, with
every stamped copy in that entry. Cancel and an unchanged pose
preserve the existing undo and redo history.

Malformed parameters and non-finite results return `invalid_params`. Entity and duplicate errors
use the existing [hierarchy error codes](hierarchy.md), including `hierarchy_no_entities`,
`hierarchy_entity_missing`, `hierarchy_entity_internal`, `hierarchy_feed_owned`, `hierarchy_cycle`,
`hierarchy_no_guid`, and `hierarchy_scene`.

`readout` is the step the viewport shows beside the gizmo during the drag, or `null`:

| Key | Meaning |
|---|---|
| `kind` | `distance` for move, `angle` for rotate, `factor` for scale. |
| `value` | The distance in the project's length unit, the angle in degrees, or the scale factor furthest from 1. |
| `unit` | The length unit symbol (`mm`, `cm`, `m`, `km`, `in`, `ft`, `yd`, `mi`), `°`, or empty for a factor. |
| `snapped` | Whether snapping set the value. |
| `text` | The localized text as drawn, for example `Moved 200.00 cm` or `Turned 45.0° (snapped)`. |

The length unit comes from `length_unit` in the `[editor]` table of the project's `Regia.toml`, and
defaults to meters. `amount` and `motion` stay in meters whatever the display unit is.

To verify a cancellation, compare `editor.history` before and after the request, then read the
entities again. The viewport keys are in [During a transform drag](../user-guide/editor-guide/viewport.md#during-a-transform-drag).

## `editor.modal_transform`

The keyboard transform: Shift+W moves, Shift+E rotates and Shift+R scales the selection from the
pointer, with no handle grabbed. It runs in the active viewport pane, even with the select tool or
with that pane's gizmo hidden. It needs `edit_scene` permission.

A call with `start` queues the transform. The active pane starts it from the pointer the next time
it draws, so read the state again (or `wait_until` on it) before stepping. Later calls press axis
chords, type the amount, and confirm or cancel, as the keys do. A call with no parameters reads the
state.

| Parameter | Meaning |
|---|---|
| `start` | `translate`, `rotate`, or `scale`. Needs a selection. Cannot be combined with the other parameters. |
| `constraints` | Up to 32 successive `{ axis, plane? }` chords, as the X, Y and Z keys (Shift+X, Shift+Y and Shift+Z for a plane). Repeating a chord toggles World and Local. |
| `amount` | The typed amount, a number or a numeric string: meters, degrees, or a scale factor. An empty string clears it. Without a constraint a typed rotation turns about the view axis and a typed scale is uniform. The string may also be a typed entry from the grammar below. |
| `confirm` | Commit the preview as one undo step (Enter or a left click). |
| `cancel` | Restore the starting poses (Esc or a right click). |

```json
{ "method": "editor.modal_transform", "params": { "start": "rotate" } }
{ "method": "editor.modal_transform", "params": { "constraints": [{ "axis": "z" }], "amount": "90", "confirm": true } }
```

The result has `pending` (the queued tool or `null`), `live` (the running tool or `null`),
`constraint` (`{ axis, plane, space }` or `null`), `typed` (the amount as typed), `field` (the
0-based active field index of a multi-field entry, cycled by Tab), `committed`, and `canceled`. A
confirmed change adds one undo entry; a cancel and an unchanged pose leave the history as it was.
The tool, the pane and the camera are view state and never enter the history.

| Error | Meaning |
|---|---|
| `modal_transform_not_live` | No keyboard transform is running. Call with `start`, let the viewport draw a frame, then step. |
| `modal_transform_no_selection` | `start` with nothing selected. |
| `typed_too_long` | `amount` exceeds the 32-byte typed-entry limit. |
| `typed_syntax` | `amount` does not match the typed-entry grammar, or a scale factor is not positive. |
| `typed_unit_mismatch` | A unit or entry form does not match the active tool (for example an angle unit or `<angle` during a move, a length unit or coordinates during a rotate, or any unit/coordinate form during a scale). |
| `typed_not_finite` | A number or its unit-converted value overflows `f32`. |
| `invalid_params` | An unknown tool, a malformed chord, a wrong parameter type, `start` combined with step parameters, or `confirm` with `cancel`. |

### Typed entry grammar

The `amount` the keys or `editor.modal_transform` type is one of five forms, parsed by
`regia_editor::viewport::typed_entry`. Only a translate drag takes coordinate forms; a rotate takes an
amount or an angle, and a scale takes a bare positive factor.

| Form | Example | Meaning |
|---|---|---|
| Plain number | `2`, `90`, `3cm` | Distance along the drag or constraint axis (meters), an angle (degrees), or a scale factor. A trailing `mm cm m km in ft yd mi` converts a length; `deg` or `°` marks an angle. |
| Absolute | `1,2,3` | Place at `x,y,z` meters (a missing `z` is zero). |
| Relative | `@1,2,3` | Move by `dx,dy,dz` meters from the drag's start. |
| Angle only | `<45` | Turn by `angle` degrees. |
| Polar | `5@45` | Move `distance` meters at `angle` degrees in the view plane (angle zero to the right, positive upward). |

**Tab** (and **Shift+Tab**) cycles the active field of a multi-field entry. **Enter** commits one
undo step and **Escape** restores the starting pose. Snap and axis constraints still apply: the
constraint's axis mask picks which components of an absolute, relative, or polar entry change. A
failed or partial entry keeps the last valid preview.

```json
{ "method": "editor.modal_transform", "params": { "start": "translate" } }
{ "method": "editor.modal_transform", "params": { "amount": "1,2,3", "confirm": true } }
```

Two related controls share the viewport's transform keys:

- `editor.set_tool { cycle: true }` steps the tool through translate, rotate, and scale, as Space
  does (the select and combined tools step to translate).
- `editor.set_viewport { pane, gizmo_hidden }` hides the transform gizmo in one pane, as the
  `gizmo.toggle_pane` command does for the active pane. The pane then shows a "Gizmo hidden" badge;
  `editor.viewport_badges { pane, show_gizmo: true }` is that badge's click, and its result reports
  `gizmo_hidden`.
