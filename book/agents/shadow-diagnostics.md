# Shadow diagnostics (why a sun shadow looks wrong)

A sun shadow can look wrong in a few distinct ways: blocky, with a visible line where its
sharpness changes, lit through a thin wall, detached from the object that casts it, or speckled
with its own self-shadow. Each has its own cause and its own fix. This page shows how to get a
number for each one before you change anything, and which debug view shows it on screen
(ADR-10977).

`render.shadow_stability` covers the remaining way, shimmer while the camera moves
([Shadow stability](shadow-stability.md)).

## Get the numbers

`render.shadow_diagnose` looks through the top camera at the sun's shadow and returns, for the
sun, the numbers and a list of hint codes:

```json
{ "method": "render.shadow_diagnose", "params": {} }
```

How it measures: the active profile's sun cascades are placed on the CPU exactly as the renderer
places them (the same code path as `render.shadow_stability`). One camera ray per sampled pixel
finds the surface there, through the world's meshes and terrain (the `world.pick` ray cast). The
shadow map's stored depth at a texel is the nearest surface along the light ray through that
texel's center, cast into the same world. The shadow test then follows the forward shader's: the
cascade a receiver picks by its distance to the eye, the blend band at each cascade's far end, the
normal offset and constant depth bias (the same texel-relative amounts and caps), and the
receiver-plane compare. The PCF and PCSS filter kernels are not modeled: the test reads one texel.

All parameters are optional:

| Parameter | Default | Meaning |
|---|---|---|
| `view` | all numbers | Narrow the report to one view's numbers (the view names below). |
| `light` | `"sun"` | The light to diagnose. Only the sun for now (local-light atlas tiles are planned). |
| `eye`, `target` | the top camera | The camera position and the point it looks at. Pass both. |
| `sun` | the first shadow-casting directional light | The sun's travel direction. |
| `fov_y_deg`, `near`, `far` | the camera's | The lens. |
| `width`, `height` | the primary window, else 1920 x 1080 | The frame size in pixels. Texels per pixel depends on it. |
| `samples` | 4096 | The most pixels to sample, on an even grid (1 to 65536). |
| `blend_band` | 0.15 | What-if: the blend band as a share of each cascade's range. |
| `depth_bias_texels` | the renderer's | What-if: the constant depth bias in cascade texels, uncapped. The renderer uses 1 texel, at most 3 cm on fine cascades. |
| `normal_offset_texels` | the renderer's | What-if: the normal offset in cascade texels (times sin θ), uncapped. The renderer uses 1 texel, at most 4 cm on fine cascades. |
| `receiver_plane` | `true` | What-if: compare against the receiver's plane at the texel center, as the renderer does. `false` is a plain depth compare. |

The what-ifs change only the report. Nothing in the renderer changes, so you can try a fix and
see its numbers first.

It returns, for example (the numbers are illustrative):

<!-- not-a-request -->
```json
{ "lights": [ {
  "light": "sun", "samples": 4096, "stride": 23, "receivers": 3912, "outside_pixels": 140,
  "resolution": 2048, "preset": "DesktopHigh", "view": null,
  "texels_per_pixel": { "p5": 0.21, "p50": 0.94, "p95": 3.1 },
  "undersampled_pct": 12.4, "oversampled_pct": 6.0,
  "seam_pixels": 0, "leak_pixels": 0, "peter_pan_pixels": 3, "acne_pixels": 0,
  "normal_offset_leaks": 3, "depth_bias_leaks": 0,
  "cascades": [ { "cascade": 0, "split_m": 7.9, "texel_m": 0.006, "pixels": 1830,
                  "texels_per_pixel": { "p5": 0.6, "p50": 1.2, "p95": 3.4 } } ],
  "dirty_pages": 4, "resident_pages": 256,
  "pages": { "paged": true, "resident_pages": 256, "dirty_pages": 4, "cached_pages": 252,
             "cascades_skipped": 2, "atlas_tiles_drawn": 0 },
  "hints": ["raise_cascade_resolution", "lower_normal_bias"] } ] }
```

### What each number means

- **`texels_per_pixel`** (p5, p50, p95): how many shadow-map texels one screen pixel covers, the
  square root of the area ratio. Under 0.5, one texel spans two pixels or more and the shadow edge
  looks blocky. Over 2, the map spends texels the screen cannot show. Each cascade has its own
  percentiles under `cascades`. The heat map includes the off-center perspective view-angle
  factor (ADR-11209); its denominator is capped for grazing receivers.
- **`undersampled_pct`**, **`oversampled_pct`**: the share of receivers under 0.5 and over 2.
- **`seam_pixels`**: receivers whose right or lower neighbor reads a different cascade without a
  blend between them (the cascade mix jumps by more than half a cascade). That is the line where
  the shadow's sharpness changes.
- **`leak_pixels`**: receivers that are occluded (a ray toward the sun meets a surface, and the
  unbiased test sees the occluder in front in their texel and its eight neighbors) but the biased
  test lights. Light comes through a wall or a roof. A receiver that faces away from the sun counts
  here too.
- **`peter_pan_pixels`**: the same, with the occluder within 4 texels of the receiver: a gap at
  the foot of the caster, so the object seems to float.
- **`normal_offset_leaks`**, **`depth_bias_leaks`**: of the leaks and peter-panning, those the test
  would shadow without the normal offset, and without the depth bias. They tell you which bias did
  it.
- **`acne_pixels`**: unoccluded receivers whose texel holds their own surface, and whose bias does
  not cover the compare's error (the receiver-plane depth's precision, or half a texel's slope
  with `receiver_plane: false`). They shadow themselves in a speckled pattern.
- **`dirty_pages`**, **`resident_pages`**: the renderer's last frame. Resident pages are the paged
  cascades' 8 x 8 pages each (0 when the profile does not page its cascades); dirty pages were
  redrawn that frame. `null` without a runtime renderer.
- **`stride`**: the sample grid's step in pixels. Counts are of sampled pixels, so a thin seam is
  counted about once per `stride` pixels of its length.

### Hint codes

| Code | When | What to do |
|---|---|---|
| `raise_cascade_resolution` | More than 10 % of receivers are under 0.5 texels per pixel. | Raise the cascade resolution (`csm_resolution`) or shorten the shadow distance. |
| `move_split` | One cascade's median is under 0.5 while another's is over 2. | Move the split between them: the near cascade covers too much or the far one too little. |
| `raise_normal_bias` | Acne, at least half of it on grazing receivers (n · l under 0.5). | Raise the normal offset. |
| `lower_normal_bias` | The normal offset alone lights occluded receivers. | Lower the normal offset. |
| `raise_depth_bias` | Any acne. | Raise the constant depth bias. |
| `lower_depth_bias` | The depth bias alone lights occluded receivers. | Lower the depth bias. |
| `blend_band_too_narrow` | Any seam pixel. | Widen the cascades' blend band. |

### Refusals

| Reason (`data.reason`) | Code | When |
|---|---|---|
| `shadow_no_camera` | `F0003` | No camera in the app and no `eye`. |
| `shadow_no_sun` | `F0003` | No shadow-casting directional light and no `sun`. |
| `shadow_light_unsupported` | `F0002` | `light` names anything but `"sun"`. |
| `shadow_view_unknown` | `F0002` | `view` is not one of the shadow views. |
| `invalid_value` | `F0002` | A parameter has the wrong type or is out of range, `eye` without `target`, `far` not past `near`. |

## See it

`render.set_debug_view { "mode": "<name>" }` switches the frame to one of the shadow views. They
draw on the forward path, on the visibility-buffer path when it is on, and on the Mobile forward's
lite tiers. On the forward and visibility-buffer paths they classify each pixel with the normal the
cascade compare uses, the rasterized triangle's (the visibility buffer's face normal), not the shading
normal: a normal map or a smoothed vertex normal that leans away from the sun does not paint a
sun-facing triangle as a leak or a back face. On the lite tiers they show the lite sun: the cascade is picked by camera depth, every
handover between cascades is a hard seam (only the last cascade fades out), and the bias check uses
the lite shader's slope-scaled bias. On a phone the first frame after switching to a shadow view builds the lite
view pipelines (a short hitch); lightmapped draws on the lite tiers keep the base color. `render.shadow_diagnose`
models the desktop shader only.

| Mode | What it shows |
|---|---|
| `shadow_texel_density` | Texels per pixel as a heat map: blue at 1/4 or less (blocky), green at 1 (matched), red at 4 or more (wasted). Receivers facing away from the sun are dark grey. |
| `shadow_cascade_seams` | Each cascade in its color (red, green, blue, yellow), lighter over its blend band, magenta where the next pixel along the steepest distance change jumps by more than half a cascade (a seam). |
| `shadow_bias_check` | The receiver's own texel, one load: red where a receiver faces away from the sun yet the biased compare passes (leak), cyan where an occluder in front sits closer than the bias (peter-panning), yellow where the bias does not cover half a texel of the receiver's slope (acne). Grey by n · l elsewhere. |
| `shadow_pages` | The cascade's 8 x 8 page grid as a checker in the cascade colors, page edges dark. |
| `shadow_depth` | The cascades' depth maps tiled 2 x 2 over the screen, near black to far white. |
| `shadow_cascades` | The cascade each pixel reads (the older view). |

The views are drawn from the same uniforms the shadow test reads, without screen-space
derivatives, so they read the same on both paths. The view uses the shader's own biases; the
numbers above can also try what-ifs.

## Walkthrough: "my shadow looks blocky"

1. `render.shadow_diagnose { "view": "shadow_texel_density" }`. Read `texels_per_pixel.p50` and
   `undersampled_pct`, then the per-cascade medians.
2. If the hints say `raise_cascade_resolution`, raise the profile's cascade resolution. If they
   say `move_split`, the near cascade is stretched: move its split nearer.
3. `render.set_debug_view { "mode": "shadow_texel_density" }` and take a screenshot to see where
   the blue is.
4. After the change, run step 1 again: the median should move toward 1 and `undersampled_pct`
   under 10.

For a line across the ground, run `{ "view": "shadow_cascade_seams" }`; for light through a wall
or a floating object, `{ "view": "shadow_bias_check" }`, then try `normal_offset_texels` or
`depth_bias_texels` what-ifs until the leak counts are 0 and `acne_pixels` stays 0.

## Limits

- The sun only. Local lights' atlas tiles and the far-shadow view (which casters each far cascade
  holds) are planned with the far-shadow cadence work.
- One texel per test: the PCF and PCSS kernels soften edges the report counts as hard.
- The near sun tile (Desktop High and Ultra) is not modeled; receivers there are measured on the
  cascades.
- Counts are of sampled pixels (`stride`).
- On Adreno GPUs the full forward and visibility-buffer paths do not draw the shadow views (the
  frame shows the base color): the views do not fit under the shader size that links there. The Mobile forward's lite views
  still draw.
