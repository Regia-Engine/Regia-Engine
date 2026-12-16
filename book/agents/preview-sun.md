# Preview sun and sky

ADR-13270. Code: `regia_editor::preview_sun`. The user's view: viewport **Show ▸ Preview sun and sky…** (also in the
status bar's quick settings) opens a small popup.

When the level has no visible directional light and Show ▸ **Preview sun when the level has none** is on (the
`preview_light` flag of `editor.set_viewport`), the viewport lights the scene with
a preview sun: a directional light the editor adds to the picture only. It is never saved, never part of the level and
never on the undo stack. The popup aims it and, in one step, turns it into a real light in the level.

## The popup

- A direction disc: the sun seen from above. Drag it (or click) to aim the sun; the center is the zenith, the rim the
  horizon. With the disc focused, the arrow keys move the sun 5 degrees (Left and Right change the azimuth, Up and
  Down the altitude).
- **Altitude** (-90 to 90 degrees above the horizon) and **Azimuth** (degrees clockwise from -Z toward +X, seen from
  above) fields.
- **Reset** returns to the default direction (the light travels along `[-0.577, -0.577, -0.577]`).
- **Add to level** spawns a `Sun` entity with a `DirectionalLight` aimed like the preview (its color and
  100,000 lux) at the camera's focus point and selects it. When the level's sky follows a clock
  (`atmosphere.time_of_day`), the same step clears the clock so the sky follows the new light. The whole add is one
  undo step: Edit ▸ Undo removes the light and restores the clock. The button is disabled while the level already
  has a sun.

Every edit in the popup changes the preview at once (the next frame renders with the new direction).

## Methods

| Method | Params | Result | Notes |
|---|---|---|---|
| `editor.preview_sun` | `altitude_deg?`, `azimuth_deg?`, `direction?` `[x, y, z]`, `reset?`, `open?` | `{ open, altitude_deg, azimuth_deg, direction, toward_light, shown, level_has_sun }` | View state: never undone or saved. With no params it only reports. `direction` is the travel vector; `toward_light` points at the sun. `shown` is whether the preview lights the viewport now (no level sun, `preview_light` on, not game view). |
| `editor.preview_sun_add` | none | the same keys plus `entity`, `guid`, `cleared_time_of_day`, `undo_depth` | One undo step (`editor.undo` reverts it). |

Refusals (`data.code`):

- `preview_sun_bad_params`: a non-number angle, an altitude outside -90 to 90, a `direction` that is not three
  finite numbers or is zero, a non-boolean `reset` or `open`, or more than one of `reset`, the angles and `direction`.
- `preview_sun_level_has_sun`: `editor.preview_sun_add` while the level already has a visible directional light.

```console
$ regia agent call editor.preview_sun '{"altitude_deg":20,"azimuth_deg":135}'
$ regia agent call editor.capture_viewport --out low-sun.png
$ regia agent call editor.preview_sun_add
$ regia agent call editor.undo
```

```json
{ "method": "editor.preview_sun", "params": { "open": true, "altitude_deg": 35 } }
```

The popup's buttons are parity actions (`preview_sun.open`, `preview_sun.reset`, `preview_sun.add`;
`editor.actions { panel: "preview_sun" }` lists them).
