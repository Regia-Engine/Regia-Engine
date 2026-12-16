# Ambient tint

A frame without image-based lighting lights its surfaces with a **flat ambient**: `ambient_lux` spread over a
procedural sky, plus a neutral floor inside interiors. Its hue comes from that sky, so shadows read slightly
blue outdoors and gray indoors. The ambient tint multiplies that light by a linear RGB factor, so a level can
give its shadows a color (a red-lit cave, a green swamp, a warm dusk) without an environment map. ADR-14592.

| Method | Permission | What it does |
|---|---|---|
| `render.get_ambient_tint` | read | `{ rgb, max }`; `rgb` is `[1, 1, 1]` when untinted. |
| `render.set_ambient_tint` | edit_scene | `{ rgb: [r, g, b] }`, linear multipliers of 0 or more; answers `{ before, after }`. |

```sh
regia agent call render.get_ambient_tint '{}' --project <project>
regia agent call render.set_ambient_tint '{"rgb": [1.0, 0.55, 0.35]}' --project <project>
regia agent call render.set_ambient_tint '{"rgb": [1, 1, 1]}' --project <project>
```

Every part of the renderer that lights with the flat ambient takes the tint:

| Where | What is tinted |
|---|---|
| Forward shader (desktop, visibility buffer) | The flat sky term and the interior floor |
| Lite forward shader (Mobile tiers) | The same terms |
| Irradiance probes (DDGI) | The flat sky the probes trace when image-based lighting is off |
| Ray-traced reflections | The flat sky a missed ray returns and the ambient on a hit |
| Terrain and other shared draws | Their flat sky and ground ambient |

- The sun, local lights, ambient volumes, emissive surfaces and image-based lighting are unchanged. With
  image-based lighting on there is no flat ambient, so the tint has no effect.
- With the tint `[1, 0, 0]` and image-based lighting off, a white surface in shadow reads red only: the green
  and blue channels get no ambient at all.
- `[1, 1, 1]` is untinted and the default, so default frames are unchanged. Channels clamp to 0-16 in the
  renderer; a non-finite channel is read as 1. The agent refuses negative channels with `invalid_params`.
- It is not saved and applies from the next frame. A held static screen is redrawn when the tint changes.
- In Rust: `FrameRenderer::set_ambient_tint([1.0, 0.55, 0.35])` (through `RuntimeRenderer`);
  `FrameRenderer::ambient_tint()` reads it back.

## Known limits

- The offline path tracer (`regia_pt`) lights its uniform sky with the untinted `ambient_lux`.

## Errors

- `F0003` (not found): the app has no runtime renderer.
- `invalid_params` (`F0002`): `rgb` is missing, not three numbers, or has a negative channel.
