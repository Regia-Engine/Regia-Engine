# Planar reflections (agents)

Planar reflection views mirror the world about a flat reflector (a pond, a floor mirror) into a
texture (ADR-14607; the mirror composite is ADR-15274; the feature is described in
[Planar reflections](../systems/planar-reflections.md)). One read-only method reports what the
newest frame did with them. Two more methods spawn and list `PlanarReflector` entities, and one
sets the mirror composite's debug view.

## `render.planar_reflections`

No params. Permission: read.

```json
{"jsonrpc":"2.0","id":1,"method":"render.planar_reflections","params":{}}
```

Result:

```json
{
  "budget": { "max_views": 2, "max_texels": 4147200, "source": "preset" },
  "reflectors": 2,
  "screen_space": 0,
  "drawn": 1,
  "texels": 518400,
  "cpu_ms": 0.82,
  "gpu_ms": 0.61,
  "seq": 418,
  "rows": [
    {
      "entity": 4294967313,
      "drawn": true,
      "skip": null,
      "distance": 6.5,
      "size": [960, 540],
      "view_id": "0xfd01000000000000",
      "clip_from_world": [1.2, 0.0, 0.0, 0.0, 0.0, -2.1, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, -10.5, 0.1, 10.0],
      "cpu_ms": 0.82,
      "gpu_ms": 0.61,
      "error": null
    },
    {
      "entity": 4294967314,
      "drawn": false,
      "skip": "too_far",
      "distance": 210.0,
      "size": [960, 540],
      "view_id": null,
      "clip_from_world": null,
      "cpu_ms": 0.0,
      "gpu_ms": 0.0,
      "error": null
    }
  ]
}
```

| Key | Meaning |
|---|---|
| `budget` | `max_views` and `max_texels` of the frame; `source`: `resource` (a `PlanarReflectionBudget` resource the host inserted), `preset` (the render preset's row) or `platform_default` (a customized profile: the platform's default preset's row). Mobile and Deck presets draw none. |
| `reflectors` | `PlanarReflector` entities set to `Reflection::Planar` with a usable transform. |
| `screen_space` | `PlanarReflector` entities set to `Reflection::ScreenSpace`, or whose transform gives no plane (a zero or non-finite scale). |
| `drawn`, `texels` | Views drawn and their texels summed. |
| `cpu_ms`, `gpu_ms` | Time of every view drawn (GPU time lags two frames and is 0 without GPU timing). |
| `seq` | Frames published; 0 before the first `Render` schedule planned reflections. |
| `rows` | One per planar reflector. |

Each row: `entity` (`Entity::to_bits`), `drawn`, `skip` (null when drawn, else `off`, `behind_plane`,
`too_far`, `out_of_view` or `budget`: the surface falls back to screen-space reflections), `distance`
(meters from the camera to the reflector's bounds), `size` (the view's pixels), `view_id` (hex id of
the texture view holding the image, null before the reflector first drew), `clip_from_world` (the
mirrored camera's world-to-clip, column-major, including the left-right flip of the stored image;
null when not drawn), `cpu_ms`, `gpu_ms`, and `error` (the render error when a planned view failed).

## What reads the image

A water body on the reflector's plane samples the image of the reflector drawn for the window
camera (ADR-14835). `water.state` shows it in `last_frame`: `planar_reflection` is true when a
reflection was bound and at least one body reads it, and `planar_reflection_bodies` counts those
bodies. With the row `drawn: false` (any skip reason), the water keeps screen-space reflections and
`planar_reflection` is false.

## Checks an agent can run

- Put the camera under the water: the row says `behind_plane`.
- Move the camera past `max_distance`: `too_far`; turn away from the surface: `out_of_view`.
- Run with the Steam Deck or a Mobile preset: every row says `off` and `budget.max_views` is 0.
- With more reflectors than `budget.max_views`, the nearest draw and the rest say `budget`.
- Put an object behind the camera over a pond with a planar reflector: a screenshot shows it in the
  water, `render.planar_reflections` has the row `drawn: true`, and `water.state` has
  `last_frame.planar_reflection: true`.

## `render.planar_reflector_add`

Spawns a `PlanarReflector` whose local +Y is the plane normal. Permission: edit the scene.
Every parameter is optional. `{}` spawns a horizontal surface through the origin, 20 m across
(`half_extents` `[10, 0.05, 10]`), named `Planar Reflector`, with the default settings
(resolution scale 0.5, max distance 150 m, clip bias 0.02 m, full shadow quality, no roughness blur).

```json
{"jsonrpc":"2.0","id":1,"method":"render.planar_reflector_add","params":{"origin":[0,0,0],"normal":[0,1,0],"half_extents":[4,0.05,4],"resolution_scale":0.5,"max_distance":80,"clip_plane_bias":0.02,"reduced_quality":false,"roughness_blur":0,"name":"Pond"}}
```

| Param | Meaning |
|---|---|
| `origin` | World point the plane passes through. Default `[0, 0, 0]`. |
| `normal` | Front side. Default `[0, 1, 0]`. A zero or non-finite normal is refused. |
| `half_extents` | Local box. Signs are dropped. Default `[10, 0.05, 10]`. |
| `resolution_scale` | Fraction of the main view, `0.0625..=1`. Default `0.5`. |
| `max_distance` | Meters, `0..=10000000`. Default `150`. |
| `clip_plane_bias` | Meters, `0..=100`. Default `0.02`. |
| `reduced_quality` | One cascade, a shadow map of at most 512, half the local shadow atlas, no contact or extra directional shadows. |
| `roughness_blur` | Extra blur of the mirror composite, screen radii per unit of perceptual roughness, `0..=64`. `0` is one tap. Water keeps its ripple distortion; this blur is the mirror pass. |
| `name` | Entity name. An empty string uses the default. |

A wrong JSON type (a string where an array or number is required) answers `F0002`. A finite-shape
problem answers `planar_reflector_bad_params`.

Result: `{ entity, name, origin, normal, half_extents, resolution_scale, max_distance, clip_plane_bias, reduced_quality, roughness_blur }`.
`normal` is unit length. The settings are the sanitized values.

## `render.planar_reflectors`

No params. Permission: read. Lists entities that carry a `PlanarReflector`. This is the component
list, not the newest frame (`render.planar_reflections` is that report).

```json
{"jsonrpc":"2.0","id":1,"method":"render.planar_reflectors","params":{}}
```

Each row: `entity`, `name` (null without a `Name`), `origin` and `normal` (null without a
`GlobalTransform`), `half_extents`, `kind` (`planar` or `screen_space`), and the five planar
settings (null when `kind` is `screen_space`).

## `render.planar_reflection_debug`

Permission: edit the scene. `mode` is required: `off`, `texture` or `corner`.

| Mode | What the mirror composite draws |
|---|---|
| `off` | Mirror pixels only (perceptual roughness under 0.01, on a reflector plane). |
| `texture` | The reflection colour on every pixel that lies on a reflector, with no roughness test. |
| `corner` | `texture`, and the first reflection blitted into the top-left quarter of the frame. |

```json
{"jsonrpc":"2.0","id":1,"method":"render.planar_reflection_debug","params":{"mode":"texture"}}
```

A missing or unknown `mode` answers `planar_reflection_debug_bad_mode`. A value that is not a
string answers `F0002`. The call stores a `PlanarReflectionDebug` resource and, when a
`RuntimeRenderer` is present, sets the same code on the frame renderer. Offscreen tests that do
not call this stay on `off`.

## Error codes

| Code | When |
|---|---|
| `planar_reflector_bad_params` | `render.planar_reflector_add`: `origin`, `normal` or `half_extents` is not three finite numbers, or `normal` is zero. |
| `planar_reflection_debug_bad_mode` | `render.planar_reflection_debug`: `mode` is missing or not `off`, `texture` or `corner`. |
| `F0002` | A parameter is present with the wrong JSON type. |
