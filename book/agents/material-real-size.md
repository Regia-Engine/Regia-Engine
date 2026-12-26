# Material real-world size and 16-bit height maps

A surface authored from a physical scan or tileable sheet has a known physical tile size in
millimeters and often needs 16-bit height precision so parallax relief does not show 8-bit
stair-stepping. Materials carry both end to end (ADR-15974).

| Where | Name |
|---|---|
| Authored field | `real_size_mm: Option<[f32; 2]>` in `.material.ron` v8 ([materials](../user-guide/materials.md)). |
| glTF import | `extras.real_size_mm: [width_mm, height_mm]` on a glTF material ([glTF extensions](../user-guide/gltf-extensions.md)). |
| Runtime fields | `LabMaterial::real_size_mm`, `StandardMaterial::real_size_mm`, `LabMaterial::height_map_16: Option<LabHeight16>`. |
| UV scale helper | `regia_asset::real_size_mm_to_uv_scale`, `MaterialAssetRon::world_uv_scale`, `StandardMaterial::world_uv_scale`, `LabMaterial::world_uv_scale`. |
| Cooked 16-bit height | `CookedTexture` carrying uncompressed KTX2 `VK_FORMAT_R16_UNORM` (`cook_texture_height16`, `cook_png_height16_texture`). |

## Real-world size and UV scale

`real_size_mm` stores `[width_mm, height_mm]` in millimeters for one UV tile (`[0, 1] x [0, 1]`).
Both components must be finite and strictly positive when present; `None` is the default and keeps
existing material behavior bit-for-bit identical.

`real_size_mm_to_uv_scale([w_mm, h_mm])` returns `Some([1000.0 / w_mm, 1000.0 / h_mm])` in tiles
per meter (or `None` if an input is non-finite, non-positive, or produces a non-finite reciprocal).
World-aligned and triplanar projections multiply world-space meter coordinates by this scale: a
`[500.0, 500.0]` mm material returns `[2.0, 2.0]` and tiles twice across a 1 m plane. Standard
UV0-mapped meshes keep using their authored UV0 stream unchanged.

In the editor, the material inspector shows a **Physical size** toggle and **Width (mm)** /
**Height (mm)** controls with undo support and a live world UV scale readout.

## 16-bit material height maps

When a 16-bit PNG (or other 16-bit image source the pipeline reads) is referenced as
`hard_surface.parallax.height_map` by a `.material.ron` file, the project cooker encodes it as a
`CookedTexture` containing an uncompressed single-channel KTX2 `VK_FORMAT_R16_UNORM` mip chain
instead of squeezing to 8-bit `RGBA8` or `BC4`.

- Unreferenced 16-bit PNGs keep cooking as `regia_asset::Heightfield` for terrain and external
  heightfield tools.
- Setting `heightfield: Some(true)` in `.meta` overrides material detection and keeps the standalone
  `Heightfield` path.
- At runtime, `CompressedTexture::decode_r16()` decodes the `R16_UNORM` mip losslessly into
  `LabHeight16`. When uploading the material auxiliary texture, the forward renderer packs
  `(height16, curvature16)` into `Rg16Unorm` (when `TEXTURE_FORMAT_16BIT_NORM` is supported) or
  `Rg16Float` otherwise, keeping the existing shader bindings unchanged.
- Materials without a 16-bit height map keep the exact existing 8-bit `Rgba8Unorm` path.

## Agent methods

`material.real_size { entity }` returns the entity's material physical size, derived world UV scale,
and height-map bit depth:

<!-- not-a-request -->
```json
{
  "entity": 4294967301,
  "real_size_mm": [500.0, 500.0],
  "world_uv_scale": [2.0, 2.0],
  "height_map": {
    "present": true,
    "bit_depth": 16,
    "width": 256,
    "height": 256
  }
}
```

When `real_size_mm` is unset, both `real_size_mm` and `world_uv_scale` are `null`. When no height
map is bound, `height_map.present` is `false` and `bit_depth`, `width`, `height` are `null`.

`material.set_real_size { entity, real_size_mm }` sets `real_size_mm` to `[width_mm, height_mm]`
or clears it with `null` (copy-on-write on the entity's material) and returns
`{ entity, before, after }`.

Errors: `F0002` when `real_size_mm` is missing, not `null` or a 2-element array of finite positive
numbers, or overflows the UV scale; `F0003` when the entity has no `MeshRenderer`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
material.real_size {"entity": 4294967301}
material.set_real_size {"entity": 4294967301, "real_size_mm": [500.0, 500.0]}
```
