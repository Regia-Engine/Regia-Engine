# UI software cursor (agents)

ADR-273 I10, ADR-1842. Code: `regia_ui::soft_cursor`.

With the cursor enabled, a stick (the right one by default) moves a drawn cross over the window and the right trigger acts
as the primary mouse button. The movement goes through `UiPointer`, so hover, press, drag, click and tooltips behave as
with a mouse. Movement rule (`step_cursor`): a radial dead zone (default 0.15) rescaled so motion starts smoothly at its
edge, a squared response for fine control near the center, full-deflection speed 900 px/s by default, y up on the stick
meaning up on screen, and clamping to the window. The cursor appears on the first stick movement, starts where the real
pointer was, and a real mouse move hides it again. It is drawn above the layout debug overlay. The face-button navigation
(`South` submits the focused node) is unchanged.

## Snapping

An easing cursor snaps onto a nearby focusable node. `snap` switches it (on by default; the cursor itself is off by
default):

- When the stick is let go, or held below `snap_release`, the cursor moves to the nearest focusable node whose visible
  rect is within `snap_radius`. It lands 8 px inside the edge (at most half the node). A cursor that is already on a node
  stays where it is and that node becomes the target.
- A push below `snap_release` moves the cursor inside the node but not out of it.
- A push at or above `snap_release` frees the cursor. The node it left takes it again only after the cursor has been
  farther than `snap_radius` from it, or back on it.
- Never a target: a disabled node or one in a disabled subtree, a hidden node, `FocusMode::None`, a node scrolled out of
  view, a node covered at the landing point, and a node outside the top input layer.
- No new snap while the trigger is held, so a drag ends where the stick put it.
- Equal distances are decided by the node center, then reading order (top to bottom, left to right), then the topmost
  node. Spawn order has no effect.

## Methods

- `ui.soft_cursor { enabled?, speed?, dead_zone?, stick?, snap?, snap_radius?, snap_release?, position?, nudge? }`: with
  no parameters it reports. `position` places the cursor (physical px) without snapping it and shows it when the cursor is
  enabled; `nudge: { stick: [x, y], dt }` moves it as a stick held for `dt` seconds and then let go would, snap included,
  so a test needs no gamepad. A cursor that is not enabled moves and does not snap. Returns
  `{ enabled, active, position, speed, dead_zone, stick, snap, snap_radius, snap_release, snap_target }`; `snap_target` is
  the node that holds the cursor, or `null`. Mutating; permission `edit_scene`.

```json
{"method": "ui.soft_cursor", "params": {"enabled": true, "position": [400, 300]}}
```

## Errors

| Code | Meaning |
|---|---|
| `bad_flag` | `enabled` or `snap` is not a boolean |
| `bad_cursor` | `speed`, `dead_zone`, `stick`, `snap_radius`, `snap_release`, `position` or `nudge` is out of range or malformed |

`enabled` is a boolean; `speed` is 1–20,000 physical pixels/second (default 900); `dead_zone` is 0–0.95 (default
0.15); `stick` is `left` or `right` (default `right`). `position` is `[x, y]` in physical pixels. `nudge` is
`{ "stick": [x, y], "dt": seconds }`, with stick axes clamped to −1..1 and `dt` from 0 through 1. `snap_radius` is
0–1,000 physical pixels (default 40) and `snap_release` is 0–1 (default 0.5; the dead zone is its floor).

## Failure example

Captured CLI output from `regia agent call ui.soft_cursor '{"enabled":true,"speed":0}'`:

```text
error: method call failed: `speed` must be a number from 1 to 20000 (-32602): {"code":"bad_cursor","hint":"see the parameter list of ui.soft_cursor"}
```

## Workflow

Read the initial position, enable the cursor, then set `position` or send a `nudge` to move it deterministically. Read
`snap_target` after a `nudge` to see which node took the cursor. Use `ui.pick_at` with the returned physical position
to identify the node under it, and disable the cursor when the test is complete.
