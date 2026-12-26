# Release fragment: sprint-mask-coverage-mips (ADR-17182)

## New

- The base color image of a glTF `alphaMode: MASK` material cooks with coverage-preserving mips, using the material's
  `alphaCutoff` (0.5 when the file gives none). Foliage cards, fences and hair keep their density at distance without
  a hand-written `.meta`.
- Cook warnings: `mask_cutoff_conflict` (MASK materials of one glTF use one image with different cutoffs; the lowest
  is used) and `shared_texture_unowned` (an asset reads an image by its own id, but every model cooks it with other
  settings).

## Changed

- `alpha_cutoff: Some(0.0)` in an image's `.meta` means off: the plain mip chain, without a warning.
- `assets.texture_coverage` uses the cutoff of the cooked MASK materials when the `.meta` gives none, and reports
  `cutoff_source: "material"`.

## Fixed

- Alpha-tested textures imported from glTF no longer thin out at distance when their `.meta` has no `alpha_cutoff`.

## Upgrade

- glTF, FBX, OBJ, PLY, STL and USD sources recook once (importer versions raised).
- `regia_asset_pipeline::GltfImportResult` has a new public field, `warnings: Vec<String>`. Code that
  builds the struct with a literal must set it.
- An image that only MASK models use, with no `alpha_cutoff` in its `.meta`, now cooks at a
  `#gltf_texture/<settings hash>` variant path and id. Code that loads such an image by its own path or id should set
  `alpha_cutoff` in the image's `.meta`, which keeps the cook on the image's own id.
- `cutoff_source` of `assets.texture_coverage` can be `material`.

## Known issues

- The alpha of a material's `baseColorFactor` is not part of the derived cutoff. Set `alpha_cutoff` in the `.meta`
  for a material that scales alpha there.
