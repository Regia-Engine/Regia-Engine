# Off-screen water reflections (agents)

Screen-space reflections only see geometry already inside the main camera's viewport, so an object
above or behind the camera vanishes from water reflections. Hardware ray-traced reflections
(`rt_reflections`) run in `FrameSite::ScreenSpace` over opaque depth before translucent water
passes draw, so RT cards do not cover water either (`rt_reflections_cover_water: false`).

Off-screen water reflections (ADR-15932) render a culled, lower-detail mirrored planar view of the
opaque world and sky with an oblique clip plane at the water surface, perturb the lookup with the
water's waves and ripples, and blend valid screen-space reflection hits on top on tiers that run
water SSR. Every render preset — including Steam Deck and Android — has a budgeted path, and
planes, outline lakes, level or gently sloped streams (`WaterShape::Ribbon`) and triangle-mesh
water bodies all participate. Scenes without water do zero work.

## Tier budgets

| Preset | Mode | Scale | Max edge | Max texels | Draw distance | Sun cascades | Depth prepass | Simplified terrain | SSR blend |
|---|---|---:|---:|---:|---:|---:|---|---|---|
| `MobileLow` | `budgeted_planar` | 0.25 | 192 | 20,736 | 80 m | 0 | no | yes | no |
| `MobileHigh` | `budgeted_planar` | 0.25 | 320 | 57,600 | 120 m | 0 | no | yes | no |
| `Deck` | `budgeted_planar` | 0.25 | 320 | 64,000 | 140 m | 0 | no | yes | no |
| `DesktopLow` | `budgeted_planar` | 0.25 | 480 | 129,600 | 180 m | 0 | no | yes | no |
| `DesktopHigh` | `planar_with_ssr` | 0.50 | 960 | 518,400 | 280 m | 1 (512 px) | no | no | yes |
| `DesktopUltra` | `planar_with_ssr` | 0.50 | 1280 | 921,600 | 450 m | 2 (1024 px) | no | no | yes |
| `Cinematic` | `planar_with_ssr` | 0.50 | 1920 | 2,073,600 | 600 m | 2 (1024 px) | no | no | yes |

All tiers run `fxaa: false` and `bloom: false` in the reflection view and skip translucent layers
(no recursion). Portrait and square viewports shrink proportionally so texels never exceed
`max_texels`.

## `water.reflections`

No params. Permission: `read`.

```json
{"jsonrpc":"2.0","id":1,"method":"water.reflections","params":{}}
```

Returns:

- `plugin`: whether `WaterPlugin` installed `WaterOffscreenReflection`.
- `enabled`: whether scene-wide off-screen water reflections are turned on.
- `rt_reflections_cover_water`: `false` (hardware RT reflections run before translucent water).
- `active_tier`: active render preset name (`DesktopHigh`, `Deck`, `MobileLow`, ...).
- `policy`: active `WaterReflectionPolicy` after overrides (`mode`, `ssr_blend`, `resolution_scale`,
  `max_edge`, `max_views`, `max_texels`, `max_distance`, `clip_plane_bias`, `max_draw_distance`,
  `sun_cascades`, `shadow_resolution`, `local_shadows`, `fxaa`, `depth_prepass`,
  `simplified_terrain`, `max_visible_lights`).
- `overrides`: active overrides (`null` where following the tier default).
- `body_reflectors`: sorted entity ids carrying per-body `WaterReflector`.
- `tiers`: full policy rows for all seven render presets.
- `last_frame`: `{ bodies, drawn, texels, cpu_ms, gpu_ms, seq, rows }` where each row carries
  `entity`, `shape` (`plane`, `outline`, `ribbon`, `mesh`), `drawn`, `skip` (`null`, `off`,
  `out_of_view`, `too_far`, `behind_plane`, `budget`), `distance`, `size`, `plane`, `view_id`,
  `cpu_ms`, `gpu_ms`, and `error`.

## `water.set_reflections`

Permission: `edit_scene` (mutating). At least one parameter is required; all fields are validated
before mutating state.

| Param | Type | Range / Values | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` / `false` | Scene-wide off-screen water reflections toggle |
| `mode` | string \| null | `"auto"`, `"off"`, `"budgeted_planar"`, `"planar_with_ssr"`, or `null` | Override mode (`"auto"` or `null` restores tier default) |
| `resolution_scale` | number \| null | `0.0625..=1.0` or `null` | Reflection texture scale override |
| `max_distance` | number \| null | `0.0..=10000.0` or `null` | Distance beyond which a water body skips planar reflections |
| `clip_plane_bias` | number \| null | `0.0..=2.0` or `null` | Meters the oblique clip plane sits above the surface |
| `max_draw_distance` | number \| null | `1.0..=10000.0` or `null` | Far-plane cull distance for the mirrored camera |
| `ssr_blend` | boolean \| null | `true`, `false`, or `null` | Blend valid SSR hits over planar reflection (`null` restores tier default) |
| `entity` | integer | `WaterBody` entity id | Target body for `body_reflector` (defaults to first water body) |
| `body_reflector` | boolean | `true` / `false` | Attach or remove per-body `WaterReflector` |

Returns `{ before, after }`, each shaped like `water.reflections`.

## Error codes

| Code | Meaning |
|---|---|
| `water_reflection_invalid_mode` | `mode` is not `"auto"`, `"off"`, `"budgeted_planar"`, or `"planar_with_ssr"`. |
| `water_reflection_out_of_range` | `resolution_scale`, `max_distance`, `clip_plane_bias`, or `max_draw_distance` is non-finite or outside its documented bounds. |
| `F0002` | Unknown field, wrong JSON type, empty patch, or `entity` passed without `body_reflector`. |
| `F0003` | `WaterPlugin` is not installed, or the target entity has no `WaterBody`. |

## Checks an agent can run

1. Call `water.reflections {}`: confirm `rt_reflections_cover_water` is `false` and `tiers` lists
   budgeted rows for `Deck`, `MobileLow`, and `MobileHigh`.
2. Call `water.set_reflections {"enabled": true}` and step one frame (`play.step {"frames": 1}`):
   `water.reflections` shows `last_frame.drawn >= 1` for a visible stream or pond, and a screenshot
   reflects objects behind the camera without lag as they move.
3. Call `water.set_reflections {"enabled": false}` on a scene without `WaterReflector`:
   `last_frame.drawn` returns to `0`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
water.reflections {}
water.set_reflections {"enabled": true, "mode": "auto"}
```
