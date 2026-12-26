# Release fragment: Gaussian splat assets, renderer and agent methods (ADR-15477)

## New

- Versioned Gaussian capture assets, plain 3DGS PLY cooking, CPU projection/SH reference, and
  a Brush-derived GPU projection, radix sort and tiled alpha renderer on the existing wgpu device.
- `splat.load`, `splat.inspect`, `splat.set`, and the `gaussian-splats` agent guide. Loading is asynchronous.
- Opaque-depth rejection and premultiplied composition into the HDR frame before tonemapping.

## Changed

- Splats default off on Mobile profiles. Runtime settings control an explicit toggle and a stable-prefix
  record budget (100,000 by default).

## Fixed

- No existing behavior changes are claimed as fixes.

## Upgrade

- `ExtractedFrame` adds the public `splat_scene: SplatScene` field. Hosts constructing it with a literal
  must supply this field (usually `Default::default()`).
- New public modules: `regia_asset::gaussian_splats`, `regia_render::gaussian_splats`,
  `regia_asset_pipeline::ply_import::gaussian`, and `regia_agent::gaussian_splats`.
- New format family `gaussian-splat` v1 (`.gsplat`), loader, migration entry point, upgrade-project probe
  and `gaussian_splat_parse` fuzz target. Existing frozen layouts keep their versions.
- `FrameRenderer::set_gaussian_splats` and `gaussian_splat_stats` expose capture state and timing.
  PLY sources with 3DGS fields now cook to a splat capture rather than a triangle mesh.
- PLY importer cache version is now 1.5.0. Existing PLY sources recook automatically.
- Capture-only extracted worlds now qualify for rendering. Agent `expect` and `wait_until` predicates
  can read the `Splats` resource snapshot.

## Known issues

- Single-sample HDR only; transparent mesh/splat overlap uses sorted-alpha approximations.
- SH degree four and compressed PLY variants are not supported.
- Tile candidate traversal scales with record count times tile count; large-view capture performance
  has not been accepted. GPU buffers remain bounded by the configured count budget.
- The `gaussian_splats` golden is written but has no blessed baseline, so its test is ignored; numerical and
  depth-composition tests cover the synthetic scene.
