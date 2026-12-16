# Material samplers and anisotropic filtering

A material picks a sampler per texture slot (`MaterialSamplers`, ADR-2071): `repeat` (the
default), `clamp_to_edge` or `point_clamp`. Anisotropic filtering sharpens textures seen at a
grazing angle, such as a floor or a road running away from the camera. This page covers how the
slot samplers apply on each render path and how to change anisotropic filtering while the app
runs (ADR-14590).

## Which sampler a slot reads

- **Texture table** (a device with binding arrays): every slot reads its own sampler. A clamped
  base color beside a repeating normal map does what the material says.
- **Other paths** (devices without the table, material-graph materials, the mobile and depth
  paths): a material binds one sampler. It is the first slot in base color, normal, ORM, emissive
  order that is not `repeat`, else `repeat`. A decal sheet with a clamped base color reads the
  edge texel past UV 1 on every device.

On those paths the detail, detail-normal and aux slots follow the material's one sampler, and an
explicit `repeat` beside a clamped slot is clamped too. Exact per-slot samplers there need a
change to the material group layout, which is not in this release.

## Change anisotropic filtering

`render.set_anisotropy { anisotropy }` sets the material samplers' anisotropic filtering, the
graphics menu's "Anisotropic filtering" row. The values are `"off"`, `"1"`, `"2"`, `"4"`, `"8"`
(the default) and `"16"`. A whole number such as `4` works too. `"off"` and `"1"` both filter
trilinear with no anisotropy; they are separate rows so a menu maps one to one.

```json
{ "anisotropy": "1" }
→ { "before": { "anisotropy": "8", "clamp": 8 },
    "after":  { "anisotropy": "1", "clamp": 1 } }
```

The next frame draws with the new samplers. The renderer rebuilds the repeat and clamp samplers,
rebinds every material and the texture table to them, and measures the LOD offset that keeps
trilinear and anisotropic sampling at the same sharpness for the new clamp (once per device and
clamp). Setting the earlier value again draws the earlier frames again, pixel for pixel. The
point-clamp sampler stays nearest at every setting.

The call overrides `REGIA_MATERIAL_ANISOTROPY`. A host that drives `FrameRenderer` itself calls
`FrameRenderer::set_material_anisotropy(&device, MaterialAnisotropy::X4)` and reads the setting
with `FrameRenderer::material_anisotropy_setting`.

Errors: `invalid_params` for a missing or unknown `anisotropy`; `not_found` (`F0003`) when the
app has no `RenderDevice` or `RuntimeRenderer` (add `regia_render::RenderPlugin`).
