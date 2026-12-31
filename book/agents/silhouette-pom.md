# Silhouette POM (flat and curved)

A height map can push a surface's samples inward along the view ray, clip the silhouette by
discarding rays that leave the surface, and write pixel-depth-offset depth so shadows, ambient
occlusion and contact shadows land on the displaced surface. When a mesh supplies the optional
`CURVATURE` vertex attribute, the ray marches against the local quadric under each vertex so the
clipped silhouette follows curved geometry (rocks, columns, hull curves, tree trunks).

| Where | Name |
|---|---|
| Profile field | `RenderProfile::silhouette_pom`. Desktop Medium, High, Ultra and Cinematic. Off on Low, Deck and mobile. |
| Material fields | `HardSurfaceFactors` `pom_scale`, `pom_min_steps`, `pom_max_steps`, `pom_fade_start`, `pom_fade_end`, `pom_opt_in`, `pom_clip_mask`. |
| Authored block | `silhouette_pom` in `.material.ron` format version 9 (`fade_start`, `fade_end`, `opt_in`, `clip_mask`, `compute_curvature`). |
| Vertex attribute | `CURVATURE` (glTF `_CURVATURE`, `VEC2` `FLOAT`, `[k_t, k_b]` in `1/m`, positive = convex). Contract: `docs/formats/mesh-curvature.md`. |
| Runtime component | `regia_render::MeshCurvature(Arc<Vec<[f32; 2]>>)`. |
| Cook opt-in | `compute_curvature: true` on `GltfImporterSettings` or `MeshImportSettings` (default `false`). The field of the same name in a material's `silhouette_pom` block is stored, but no cook step reads it. |
| CPU reference | `regia_render::silhouette_pom` (`evaluate` flat, `evaluate_curved` curved) and `regia_asset::compute_vertex_curvatures`. |
| Sample | `beach_rock_silhouette.material.ron` (height scale 0.04, fade 12 m to 24 m, opt-in, clip mask). |

## Part A: Flat silhouette POM

The march is a linear search along the tangent-space view, then a secant between the last two
samples. Height 1 is the geometric surface and height 0 is the deepest point. Offset limiting caps
the ray's total UV travel at `pom_scale`. A view whose `|N·V|` is 0.15 or below turns flat relief
off; the weight is linear up to 0.35. A fade of `(0, 0)` uses 12 m and 24 m. `pom_fade_end` below
0 skips the distance fade. Between the two distances the weight is a smoothstep.

A marched coordinate outside the unit square `[0, 1]`, or where `pom_clip_mask` is set and the
height-map green channel is below 0.5, discards the fragment in both the `SILHOUETTE_POM` depth
prepass and the `SILHOUETTE_POM` colour pass.

The inset is `(1 - height) * pom_scale` metres along the geometric normal. Both `fs_depth` and
`fs_main` in the cached `SILHOUETTE_POM` pipelines write clip `z / w` of the displaced point as
`@builtin(frag_depth)`, and `shade_forward` samples directional and local shadow maps at that
displaced world position. Writing `frag_depth` and executing silhouette `discard` are confined to
the cached `SILHOUETTE_POM` pipelines so non-POM materials keep early-Z and existing goldens stay
byte-identical.

A hair material does not run silhouette POM, and a material graph does not either. A displaced
draw reads its detail maps with the first UV set: a detail projection that asks for the second UV
set ([detail UVs](detail-uv.md)) falls back to the first one while silhouette POM is active.

## Part B: Curved silhouettes (`CURVATURE` contract)

External exporters may author the optional per-vertex attribute `CURVATURE` (in
glTF JSON: `_CURVATURE`) on any mesh primitive:

| Field | Contract |
|---|---|
| Attribute name | `CURVATURE` (glTF 2.0 application-specific semantic `_CURVATURE`) |
| Components & order | `[k_t, k_b]`: `k_t` along tangent `T`, `k_b` along bitangent `B = (N × T) * w` |
| Type | Two signed `f32` (`VEC2` `FLOAT`, 8 bytes/vertex little-endian in `CookedMesh` v4 stream 6) |
| Units | `1/m` (inverse metres in object space) |
| Sign | Positive = convex (bends away from outward normal `+N`); negative = concave; `0` = flat |
| Quadric formula | `z(u, v) = -0.5 * (k_t * u^2 + k_b * v^2)` in local tangent-space metres |
| Fallback when missing | Exact flat Part A code path (`SILHOUETTE_CURVATURE` not compiled or bound; output is byte-identical to flat Part A) |

Along the inward tangent-space ray `p(r) = (-v_t r, -v_b r, -v_n r)`, Euler's directional curvature
is `k_v = k_t * v_t^2 + k_b * v_b^2` and depth below the curved base quadric is
`d(r) = v_n * r - 0.5 * k_v * r^2`. On a convex grazing ray (`k_v > 0` and `v_n^2 < 2 * k_v * H`),
the ray exits the outer shell at `r_exit = 2 * v_n / k_v`; if no height sample intersects it before
exit, the fragment discards so the silhouette follows the displaced curve.

When an asset does not supply `_CURVATURE`, opting into `compute_curvature: true` in `.meta`
(`GltfImporterSettings` or per-mesh `MeshImportSettings`) fits `[k_t, k_b]` per vertex by least
squares over the one-ring normal change (`regia_asset::compute_vertex_curvatures`). Assets that
supply `_CURVATURE` always keep their authored values.

## Where it does not run

Adreno GPUs keep the older offset march and the geometric depth, whatever the profile field or a
material's `pom_opt_in` says. The silhouette march makes the forward shader larger than the driver
links. A material with a height scale still renders there, without the clipped edge.

## What it costs

A material with `pom_scale` of 0 does not march and does not bind the displaced pipelines. The
worst case is 16 height taps, 2 secant taps and 1 mask tap, 19 per covered pixel (39,398,400 taps
at full 1920×1080 coverage). Desktop Medium and up turn the profile on; mobile and web stay off
until `pom_opt_in`.

## Agent methods

`material.silhouette_pom { entity }` returns:

<!-- not-a-request -->
```json
{
  "entity": 4294967301,
  "scale": 0.04,
  "min_steps": 8,
  "max_steps": 16,
  "fade_start": 12.0,
  "fade_end": 24.0,
  "opt_in": true,
  "clip_mask": true,
  "active": true,
  "has_curvature": true,
  "curvature_vertices": 256,
  "curved_active": true,
  "profile_enabled": null,
  "unsupported": null
}
```

`active` needs a scale above zero, no `unsupported` reason, and either `opt_in` or a profile that
enables the feature. `has_curvature` is true when the entity carries a `MeshCurvature` stream
matching its mesh vertex count, and `curved_active` is `active && has_curvature`. `unsupported` is
`hair`, `material_graph` or `null`. `profile_enabled` is `null` when the world has no render
settings.

`material.set_silhouette_pom { entity, scale?, min_steps?, max_steps?, fade_start?, fade_end?, opt_in?, clip_mask?, compute_curvature? }`
edits the material factors and optional curvature stream, returning `{ entity, before, after }`.
Omitted fields keep their value. Setting `compute_curvature: true` fits per-vertex `CURVATURE` from
the entity's mesh normals and attaches `MeshCurvature`; `compute_curvature: false` clears
`MeshCurvature` so the entity returns to the flat Part A path. The height map is not changed here.

Errors: `F0002` when a number is not finite, `scale` is negative, or a step count is outside
`1..=16` or `min_steps` exceeds `max_steps`. `F0003` when the entity has no `MeshRenderer`.
Both codes are in `errors.explain`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
material.silhouette_pom {"entity": 4294967301}
material.set_silhouette_pom {"entity": 4294967301, "scale": 0.04, "min_steps": 8, "max_steps": 16, "fade_start": 12, "fade_end": 24, "opt_in": true, "clip_mask": true, "compute_curvature": true}
```
