# Material real-world size and 16-bit material height maps

Gives `.material.ron` v8 `real_size_mm` runtime, import, editor, and agent meaning, and preserves
16-bit precision for material `height_map` textures end to end (ADR-15974). No frozen content
format changed.

## New

- **Material physical tile size (`real_size_mm`) and UV scale helper.**
  - `regia_asset::real_size_mm_to_uv_scale([w_mm, h_mm])` converts physical tile dimensions in
    millimeters into world-space UV tiling scale `[1000.0 / w_mm, 1000.0 / h_mm]` (tiles per meter)
    for world-aligned and triplanar mapping, with convenience methods `MaterialAssetRon::world_uv_scale`,
    `StandardMaterial::world_uv_scale`, and `LabMaterial::world_uv_scale`.
  - glTF import reads `extras.real_size_mm` (`[width_mm, height_mm]`) on materials into
    `GltfMaterialExtensions::real_size_mm` and `MaterialAssetRon::real_size_mm` (importer revision
    `1.17.0`).
  - `StandardMaterial::real_size_mm` and `LabMaterial::real_size_mm` carry the size from cooked and
    authored materials into the runtime (`None` keeps existing rendering bit-for-bit identical).
  - The editor material inspector exposes a **Physical size** toggle and **Width (mm)** /
    **Height (mm)** fields with undo support and live world UV scale readout.
  - Agent methods `material.real_size` and `material.set_real_size` inspect and edit `real_size_mm`,
    report `world_uv_scale`, and report material height-map bit depth (`8` or `16`). Documented in
    `book/agents/material-real-size.md`.
- **16-bit material height map cooking and runtime upload.**
  - `regia_asset_pipeline::{import_height16_source, write_ktx2_r16_unorm, generate_mips_r16, cook_texture_height16, cook_png_height16_texture}`
    encode 16-bit PNG (and other 16-bit image sources) as uncompressed single-channel KTX2
    `VK_FORMAT_R16_UNORM` inside `CookedTexture` with a full 16-bit box-filtered mip chain.
  - Project cooking (`cook_project` and live `cook_sources`) detects 16-bit PNGs referenced by any
    `.material.ron` `hard_surface.parallax.height_map` slot and cooks them to 16-bit `CookedTexture`
    (unless `.meta` sets `heightfield: Some(true)`), while keeping unreferenced 16-bit PNGs on the
    existing `regia_asset::Heightfield` path.
  - `CompressedTexture::decode_r16()` / `decode_r16_level()` decode `R16_UNORM` losslessly into
    `LabHeight16` (`LabMaterial::height_map_16`), and the forward renderer uploads packed
    `(height16, curvature16)` as `Rg16Unorm` (falling back to `Rg16Float` when
    `TEXTURE_FORMAT_16BIT_NORM` is unavailable) without changing WGSL shaders or bind groups.

## Changed

- `regia_asset_pipeline::gltf_importer_version()` bumped to `1.17.0` so glTF sources carrying
  `extras.real_size_mm` recook automatically.
- `regia_render::device::baseline_optional_features` requests `wgpu::Features::TEXTURE_FORMAT_16BIT_NORM`
  when supported by the adapter.
- `regia_editor::mesh_source` preserves 16-bit material height maps loaded from disk into
  `AuthoredSurfaceMaps::height_map_16`.

## Fixed

- None.

## Upgrade

- **Struct literals in host Rust code (breaking if constructed without `..Default::default()`):**
  - `regia_render::LabMaterial` (also re-exported as `CpuMaterial`): added
    `real_size_mm: Option<[f32; 2]>` and `height_map_16: Option<LabHeight16>` (both `None` in
    `LabMaterial::EMPTY` / `Default`).
  - `regia_render::StandardMaterial`: added `real_size_mm: Option<[f32; 2]>` (`None` in `Default`).
  - `regia_render::AuthoredSurfaceMaps`: added `height_map_16: Option<LabHeight16>` (`None` in
    `Default`).
  - `regia_asset_pipeline::GltfMaterialExtensions`: added `real_size_mm: Option<[f32; 2]>` (`None`
    in `Default`).
- **Existing `.material.ron` v7 and cooked materials:** load unchanged with `real_size_mm: None` and
  render identically to the previous release. Unreferenced 16-bit heightfield PNGs keep cooking to
  `regia_asset::Heightfield` with no change to terrain or sibling-app heightfield workflows.

## Known issues

- World-aligned and triplanar material shaders do not automatically override standard UV0 mesh
  coordinates from `real_size_mm`; hosts and shaders that want physical world-space tiling call
  `real_size_mm_to_uv_scale` / `world_uv_scale()` (ADR-15974).
