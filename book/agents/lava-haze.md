# Lava heat haze

Air above hot lava shimmers. The pass is screen-space: it offsets scene-linear texels by a
scrolling value noise, scaled by the heat weight of the column the view ray meets before the
depth hit (ADR-16606). It runs at `BeforePost`, before tonemap. The HUD is drawn after tonemap,
so the offset never smears it.

A hit on the crust (within 5 cm of the surface and inside the column) stays sharp. An object
nearer than the lava has no overlap with the hot air on the way to the hit, so it stays sharp
too. An offset shorter than a quarter pixel is left as it was loaded.

Strength `0`, or a frame with no hot column, records nothing and does not copy the colour
target. The frame is then byte-identical to one that never registered the pass.

## Strength

The field is `RenderProfile::lava_heat_haze`, clamped to 0..=4 when it is set through the agent.
At strength 1 the offset is at most 8 pixels. At strength 4 it is at most 32.

| Preset | Strength |
|---|---|
| Mobile Low, Mobile High, Desktop Low, Deck | 0 |
| Desktop High, Desktop Ultra | 1 |

Medium uses the Desktop High row, so it is 1. Cinematic copies Desktop Ultra, so it is 1.
`RenderSettings::preset` ignores the field: setting it at runtime does not change the reported
preset. Very Low stays on Desktop Low's 0.

`LavaLook::heat_haze` is still only the 0..=1 melt weight. It is not this strength.

## What a column is

Each lava body publishes one column: the body's centre, its surface height, a horizontal radius
that covers the body, and a hot-air height of 4 m. At most 32 columns are kept. The weight at a
pixel is the hottest column whose vertical slab the ray crosses strictly before the depth hit.

## Methods

- `render.lava_heat_haze` reads `{ "strength": 1.0, "preset": "desktop_high", "records_pass": true }`.
  `records_pass` is true when `strength` is above 0. It fails with a not-found error when the app
  has no `RenderSettings`.
- `render.set_lava_heat_haze { "strength": 1.0 }` sets the field and answers the new state. The
  next frame that publishes a hot column uses it.

```json
{"id": 1, "method": "render.lava_heat_haze", "params": {}}
```

```json
{"id": 1, "method": "render.set_lava_heat_haze", "params": {"strength": 0}}
```

### Error codes

| Code | Meaning |
|---|---|
| `lava_haze_bad_strength` | `strength` is missing or not a finite number from 0 to 4. |
| `F0003` | The app has no `RenderSettings`. |

## Depth and the underside

Lava is drawn from both sides, so a camera under the surface sees the underside. After the colour
pass, lava writes the scene depth (single-sample `Depth32Float` only). Fog and the haze mask read
that depth. The colour pass itself stays read-only, because it samples the scene depth.

Screen-space reflections are recorded before translucent draws. They do not see lava that was
written later in the same frame. A later pass in the same frame, and the next frame's readers,
see the depth.

A multisampled depth target is left unchanged, and the haze pass then keeps the colour, because
it cannot tell the lava surface from the bed behind it.

## Known limits

- At most 32 columns. A further lava body adds none until one of the first 32 is gone.
- The hot air is a vertical cylinder, not the body's true outline. A long river is one column
  around its mean point.
- Ribbon edges thinner than about 2 % opacity do not write depth.
- The 0.25 ms budget at 1080p is a measurement target. The test prints the pass time and does not
  fail a software renderer on it.
