# Curve extrapolation and ranged notifies (agents)

A curve says what happens past its keys: before the first key (`pre`) and after the last
(`post`). Tables, clip curves, property tracks, sequencer channels and editor curve fields all
use the same rule, so a curve plays the same in the editor and in a shipped game (ADR-14932).

| Mode | Outside the keyed span |
|---|---|
| `hold` | Keeps the value of the nearest end key (the default) |
| `linear` | Continues along the slope at the nearest end; a constant (step) end segment or a one-key curve stays flat |
| `loop` | Repeats the keyed span; the period is last key time minus first key time |
| `loop_with_offset` | Repeats the span and adds the first-to-last value change once per lap, so a ramp keeps climbing |
| `ping_pong` | Plays the span forward, then backward, then forward again |

Moving the first or last key changes the loop period at once. The Clip panel draws the parts of a
curve outside its keys dashed and dimmed. Picking on the canvas never selects an extrapolated part.

## Editor

Above the Clip panel's curve canvas, **Before** and **After** pick the modes. A pick applies to
the open curve and every other visible, unlocked curve in the curve list, as one undo step.
Changing the view never adds an undo entry. Both pickers are keyboard reachable, have accessible
names, and follow the editor's language and UI scale. The modes are saved in the clip's edit
sidecar.

A clip notify can have a **Duration** (seconds; 0 makes an instant notify). A notify with a
duration is drawn on the Clip timeline as a bar. Drag the body to move it with the length kept.
Drag the start edge to move the start with the end kept, or the end grip to change the length.
A bar stays inside the clip and keeps at least one frame (1/30 s). Each drag is one undo step.

## Agent methods

| Method | What it does |
|---|---|
| `editor.curve_extrapolation` | Reads or sets `pre` and `post` on Clip panel curves and samples them at given times |
| `editor.anim_clip` | `add_notify` and `set_notify` take `duration` (see [Animation editor](animation-editor.md#clips-and-skeletons)) |

`editor.curve_extrapolation { curves, pre?, post?, sample? }`:

- `curves` is a list of keys from `editor.curve_view { panel: "anim_clip" }` (`curve:<name>`,
  `property:<path>`) for the open clip.
- `pre` and `post` are mode names from the table above. Omit both to read without changing anything.
- `sample` is a list of up to 256 finite times in seconds. Each curve is evaluated at each time,
  inside or outside its keys.

```json
{"method": "editor.curve_extrapolation", "params": {"curves": ["curve:Lean"], "post": "ping_pong", "sample": [0.5, 2.5, 3.5]}}
{"method": "editor.curve_extrapolation", "params": {"curves": ["curve:Lean", "property:Transform.translation.y"], "pre": "linear", "post": "loop_with_offset"}}
```

It returns `{ curves: [{ key, pre, post, first, last, samples: [{ time, value, extrapolated }] }],
changed }`. `first` and `last` are the times of the first and last keys (`null` with no keys).
`extrapolated` is true for a sample outside them. `changed` is true when the call set a mode that
differed. A changing call is one entry on the undo stack (`editor.undo` restores every listed
curve); a call that changes nothing adds no entry.

**Error codes** (in `error.data.code`):

| Code | When |
|---|---|
| `unknown_curve` | A key in `curves` is not listed by the Clip panel |
| `curve_extrapolation_bad_mode` | `pre` or `post` is not one of the five mode names |
| `curve_extrapolation_bad_sample` | `sample` is not a list, has more than 256 entries, or holds a value that is not a finite number |
| `bad_notify_duration` | `editor.anim_clip` got a negative or non-finite `duration` |

## Ranged notifies at runtime

A notify with a duration is a window. While a clip plays, the animation plugin writes an
`AnimNotifyWindow` message for each change, with the entity, clip, notify index, name, payload
and phase:

- `Begin` when playback enters the window.
- `Tick { elapsed, progress }` on each later evaluation inside it. `progress` runs from 0 to 1 in
  play order (from 1 down to 0 when the clip plays backward).
- `End { interrupted }` when playback leaves it. `interrupted` is false when playback crossed the
  window's far edge, true when the window closed for any other reason: a jump out, the clip no
  longer evaluated or its weight under the notify threshold, a clip swap, the rig despawned, or the
  active-window cap. A ranged notify also writes the usual `AnimNotify` at its start time.

Every `Begin` gets exactly one `End`. A looping clip ends a window at the loop seam and begins it
again on the next lap. One step that crosses the whole window writes `Begin` and `End` with no
`Tick`. An entity keeps at most 64 open windows; opening one more ends the oldest, interrupted.
Editor scrubbing and preview probes write nothing.

Montage segment windows already had begin and end events. Their `WindowEnd` now carries
`interrupted`, which is true when the montage stops or jumps while the window is open.

`regia_animation` clip checks report three codes for windows: `bad_notify_duration` (a duration
that is negative or not finite), `notify_window_past_end` (a window that runs past the clip
end), and `notify_window_empty` (advisory: a duration so small that the end
lands on the start). The details name the
clip and the notify row (see [Animation robustness](animation-robustness.md)).
