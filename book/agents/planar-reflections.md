# Planar reflections (agents)

Planar reflection views mirror the world about a flat reflector (a pond, a floor mirror) into a
texture (ADR-14607; the feature is described in
[Planar reflections](../systems/planar-reflections.md)). One read-only method reports what the
newest frame did with them.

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
