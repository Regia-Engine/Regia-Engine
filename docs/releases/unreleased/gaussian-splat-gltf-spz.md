# Release fragment: Gaussian splat import from glTF and SPZ (ADR-16762)

## New

- glTF and GLB files that use `KHR_gaussian_splatting` cook to the same splat asset as a 3DGS PLY:
  positions, rotations, extents, opacity and spherical harmonics through degree three, with node transforms
  applied.
- `.spz` files (versions 1 to 4, degree zero through three) cook to the same splat asset.
- `editor.splat_inspect` runs the splat importer on a `.ply`, `.gltf`, `.glb` or `.spz` file and reports the
  format, splat count, SH degree, SPZ version, color space and what was left out. It writes nothing.
- Fuzz targets `import.gltf_splat` and `import.spz`.

## Changed

- A glTF file whose primitives carry `KHR_gaussian_splatting`, or that lists it in `extensionsRequired`, now
  cooks to a splat asset or fails with a reason. Such a file was not read as splats before.
- `.spz` is a source extension: files with that suffix under a project's asset folders are cooked.

## Fixed

- No existing behavior changes are claimed as fixes.

## Upgrade

- `regia_asset_pipeline::ImportError` has a new variant, `Splat(SplatSourceError)`. A host that matches the
  enum without a wildcard arm needs one more arm. `ImportError::code()` returns the stable code of errors that
  have one.
- New public module `regia_asset_pipeline::splat_import`: `import_splat_file`, `import_splat_bytes`,
  `import_gaussian_gltf`, `is_gaussian_gltf`, `import_spz`, `SplatImport`, `SplatSourceInfo`,
  `SplatSourceFormat`, `SplatSourceError`.
- New pipeline dependency `ruzstd` 0.9.1 (MIT, pure Rust). Runtime crates do not use it.
- No cooked format changes. PLY sources cook as before and need no recook.

## Known issues

- SPZ degree four and splat compression extensions in glTF are refused with a clear error.
- One glTF file cannot mix splats and ordinary geometry; export them as two files.
- A node that shears, mirrors or flattens a capture is refused.
- Animation, skins and morph targets on splat primitives are left out with a warning.
