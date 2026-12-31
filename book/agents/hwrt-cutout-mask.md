# Cutout mask on the ray-query sun trace

The ray-query sun trace can test a masked caster against its albedo (ADR-16426). There is no new agent
method. The trace is still turned on with `render.set_sun_shadow_trace` and `RenderProfile::sun_shadow_trace`,
as [Hardware ray tracing](hwrt.md) describes.

## Tiers

`regia_render::hwrt::cutout_mask_tier` reads the device features, limits and backend.

| Tier | When | What a masked hit does |
|---|---|---|
| `BindingArray` | `TEXTURE_BINDING_ARRAY`, non-uniform indexing, and room for 64 texture views. Not GL, and not browser WebGPU. | Samples the albedo alpha at the hit's texture coordinate. |
| `FixedCoverage` | Everything else, including a mask shader the device refuses. | The fixed per-instance coverage hash (`MASKED_COVERAGE`). |

A scene with no masked caster stays on the fixed shader either way. The compute BVH stays on the coverage hash.
ReSTIR GI and reflections do not see masked instances: those instances use mask `0x02`, and those passes trace
with mask `0x01`.

## CPU API

These functions are the same test the shader runs. They do not need a device.

- `nearest_texel` / `nearest_alpha_byte` — the nearest texel of a texture coordinate. Rounding is half away
  from zero, then the coordinate wraps with the sign of the dividend. UV `0` wraps to the last texel.
- `interpolate_hit_uv` — barycentric interpolation. Component x is vertex 1, y is vertex 2, and vertex 0
  weighs `1 - x - y`.
- `cutout_accepts` — true when `alpha / 255` is at or above the cutoff.
- `split_cutout_triangles` — opaque indices, mixed indices, and a `CutoutPrimitiveMap`. Fully transparent
  triangles are in neither list. `source_triangle(geometry_index, primitive_index)` is the triangle in the
  mesh those indices came from. Geometry 0 is the opaque list when that list is non-empty, and the mixed
  list otherwise.

`GpuAccelMesh::geometries` carries the same split into a bottom-level build. An empty slice is the single
geometry the other fields describe. `BlasGeometry` is one indexed range and whether that range is opaque.

A mesh whose masked draws do not share one albedo, or whose albedo is missing, is not split and is not
sampled. Past 64 distinct albedos, further materials stay on the coverage hash. A fully transparent mesh
keeps its original indices; the trace rejects every candidate so the instance list does not shrink.
