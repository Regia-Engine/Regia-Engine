# Photographic grade

`render.get_curve` samples a grade curve. It does not read an entity or a world. Omitted knots are the identity line `y = x`.

```json
{ "curve": "master", "x": 0.5 }
```

`curve` is `master`, `red`, `green`, `blue` or `parametric`. `x` is a finite number from 0 to 1. `points` is eight Y values in 0..1 for a point curve (`master`, `red`, `green`, `blue`). The parametric curve uses `shadows`, `darks`, `lights` and `highlights` (−100..100) and `split_shadows`, `split_darks`, `split_lights` (percent, 0..100). A point curve samples the monotone spline through its eight knots. The parametric curve is the shadows / darks / lights / highlights shape.

Result: `{ "y": <number> }`.

| Code | When |
|---|---|
| `unknown_curve` | `curve` is missing or not one of the five names |
| `invalid_sample` | `x` is missing, not finite, or outside 0..1, or `points` is not eight finite numbers in 0..1, or an amount is outside its range |

The same settings are post-volume overrides on `render.set_post_volume` (format version 4). `null` clears a field. Defaults leave the image unchanged: global amounts of 0 and identity curves bake nothing, and the existing lift / gamma / gain path stays as it was.

| Field | Value |
|---|---|
| `curve_shadows`, `curve_darks`, `curve_lights`, `curve_highlights` | −100..100 |
| `split_shadows`, `split_darks`, `split_lights` | percent, 0..100 (grade defaults 25, 50, 75) |
| `curve_master`, `curve_red`, `curve_green`, `curve_blue` | eight Y values, 0..1, projected so they never decrease |
| `mixer_hue`, `mixer_sat`, `mixer_lum` | eight bands (red, orange, yellow, green, aqua, blue, purple, magenta), −100..100, in OkLCh |
| `vibrance` | −100..100. Positive vibrance protects a skin-hue lobe |
| `wheel_shadows`, `wheel_midtones`, `wheel_highlights` | `[hue degrees, saturation 0..100, luminance −100..100]` |
| `wheel_blending` | 0..100 (default 50) |
| `wheel_balance` | −100..100 |
| `whites`, `blacks` | −100..100 |
| `local_highlights`, `local_shadows`, `clarity` | −100..100. A separate half-resolution pass, not the grading LUT |
| `local_tone` | `null` follows the quality tier (off on mobile, Deck and Android unless forced). `true` forces the local pass on. `false` forces it off |

Global operations bake into the existing grading LUT. Local highlights, shadows and clarity run after exposure and before bloom. The editor's post-volume inspector draws the curves and wheels, and a split compare shows the photographic grade on the right half only.
