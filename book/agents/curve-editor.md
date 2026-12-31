# Animation curve editor (agents)

The Clip panel's curve editor draws one Bezier curve per channel, with a tangent mode and a
weight on each side of every key (ADR-15570). The runtime clip stays a linear baked track.
The modes and weights live on the `.animedit.ron` sidecar (format v3) and are baked when the
clip is applied.

## Channels

`editor.curve_view` lists the open clip's curves and property tracks, or the sequence curve
panel's float and vec3 components. Each row has a key (`curve:<name>`, `property:<path>`, or
`track:<index>:<component>`), a label, a palette index, and whether it is visible, locked,
soloed or edited.

| Parameter | Meaning |
|---|---|
| `panel` | `anim_clip` or `seq_curve` |
| `curve` | The row key. Omit it to list only |
| `visible` | Show (`true`) or hide (`false`) that curve |
| `locked` | Lock (`true`) or unlock (`false`). A locked curve still scrubs |
| `layout` | `overlay`, `stacked` or `normalized` |
| `ghost` | Show or hide the curve as it was before the current edits |
| `solo` | Solo (`true`) or clear solo (`false`). While any curve is soloed, only soloed curves are drawn |

View changes are not undo steps. A soloed curve is drawn even when it is hidden. Clearing every
solo restores the visibility flags.

The channel list also has **Frame all**, **Frame selected** (the selected key, or every visible
key when none is selected) and a time and value snap. Snap `0` is off. A drag of a key snaps
when the step is a finite number greater than 0. Box selection reports the keys whose screen
positions lie inside the rectangle.

## Editing one clip curve

`editor.curve_editor` edits one curve of `panel` `anim_clip`. A sequence curve is refused: use
`editor.curve_cleanup` for that panel. Each change that actually moves keys or handles is one
undo step. `evaluate` does not edit.

| Parameter | Meaning |
|---|---|
| `panel` | `anim_clip` |
| `curve` | The row key from `editor.curve_view` |
| `op` | `add_key`, `move_key`, `set_tangent`, `euler_filter` or `evaluate` |
| `index` | Key index for `move_key` and `set_tangent`, counting from 0 in time order |
| `time` | Key time in seconds for `add_key` and `move_key` |
| `value` | Key value for `add_key` and `move_key` |
| `mode` | Tangent mode for `set_tangent` |
| `left` | Incoming slope. `aligned` copies it to both sides |
| `right` | Outgoing slope |
| `weight_left` | Incoming weight, stored in `0..=1` |
| `weight_right` | Outgoing weight, stored in `0..=1` |
| `period` | `euler_filter` period. Degrees use `360`. Omitted means `360` |
| `t` | Sample time in seconds for `evaluate` |

`set_tangent` without `left` and `right` stores the mode and recomputes an automatic slope.
With a slope, `aligned` writes `left` to both sides and `broken` or `free` write the two sides.
`free` leaves the two weights independent. A weight of `1/3` is the unweighted Hermite handle.
Any other weight in `0..=1` is a weighted cubic: the control sits at `weight * span` along time
and `weight * slope * span` along value. Weight `0` puts the control on the key.

`evaluate` and the Clip canvas use the same weighted samples. `euler_filter` preserves
tangent modes and weights as it unwraps key
values so each step from the previous key lies in `(-period/2, period/2]`. A step of half a
period stays; a step of minus half a period becomes plus half a period. The fixture
`[0, 10, 350, 340]` with period `360` becomes `[0, 10, -10, -20]`.

Bake and key reduction stay on `editor.curve_cleanup` (`bake`, `reduce`, and the other tools).
Both tools sample the authored weights. Retime keeps the weights on each key, and a bake
replaces only the handles inside the selected span.
The editor's Euler filter is this method, not a second clean-up tool.

## Error codes

| Code | When |
|---|---|
| `curve_editor_bad_op` | `panel` is not `anim_clip`, or `op` is not one of the five names |
| `curve_editor_bad_mode` | `mode` is not `auto`, `auto_clamped`, `linear`, `constant`, `free`, `aligned` or `broken` |
| `curve_editor_bad_index` | `index` is missing, negative, or past the last key |
| `curve_editor_bad_time` | `time`, `value`, `t`, a slope or `period` is not a finite number, or `period` is not greater than 0 |
| `curve_editor_locked` | The curve is locked and `op` is not `evaluate` |
| `unknown_curve` | `curve` is not in the panel's list |
| `curve_view_bad_layout` | `layout` is not `overlay`, `stacked` or `normalized` |

## Example

```text
editor.curve_editor { "panel": "anim_clip", "curve": "curve:Line", "op": "evaluate", "t": 1.0 }
```

A linear key at `(0, 0)` and a linear key at `(2, 4)` answer `value` `2` at `t` `1`.
