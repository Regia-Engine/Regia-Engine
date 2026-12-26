# Regia v0.9 — mesh-map baker: height maps, matching by name, skew correction, GPU maps, batches

## New

- **Height map** (ADR-16813). `height` stores the signed distance between the low and the high surface along the cage ray. The range that a unorm map covers is in the bake result and in the sidecar.
- **Match by name.** `match_by_name` pairs low and high parts by name (`bolt_low` and `bolt_high`, suffixes configurable). A ray only hits the matched part, so parts that touch do not bleed into each other.
- **Averaged rays and skew correction.** `ray_direction: "averaged"` closes the gaps along hard edges, and `skew` straightens the details that averaged rays slant, with edge protection and an optional grayscale map.
- **GPU bakes for every map.** `device: "gpu"` now also traces ambient occlusion, bent normals, curvature and thickness in a compute shader. The CPU stays the reference.
- **Larger maps.** Up to 4096 texels in `mesh.bake_maps` and the editor panel, up to 8192 in a batch. A bake to files keeps only a band of rows in memory.
- **Batch bakes.** `mesh.bake_batch` and `regia bake-mesh-maps` bake every mesh pair of a manifest and write a report with the hash of each file.

## Changed

- The baker traces a bounding-volume hierarchy, so its cost no longer grows with texels times triangles.
- A bake to a directory gives the files their names when the whole bake is done. A cancelled bake leaves the earlier files in place.
- A failed bake now returns `message` next to `reason`.

## Fixed

- None.

## Upgrade

- `regia_agent::MeshBakeHook` has a new field `batch`. Set it to `regia_asset_pipeline::mesh_map_bake::agent_bake_batch`.
- `regia_asset_pipeline::mesh_map_bake`: `MapKind` has the new variant `Height`; `BakeSettings`, `BakeMesh`, `BakeOutput` and `MeshBakeLink` have new fields. Use `..Default::default()` or fill them.
- `.meshbake.ron` stays version 1 and gains an optional `range` line. Files without it read as before.
- New format family `meshbakebatch` version 1.

## Known issues

- For maps above 4096 texels, use a batch.
