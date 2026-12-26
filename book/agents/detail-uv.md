# Detail maps

`HardSurfaceFactors::detail_uv` (ADR-11442, ADR-16444) chooses where a mesh material's detail
maps are addressed. The albedo and the normal map stay on UV0. A second projection of the same
maps, and a triplanar blend on steep faces, are extra knobs on the same factors. The photoreal
terrain pass keeps its own fade and automatic triplanar slope on `MaterialParams`.

## Projections

- `uv0` (`DetailUv::Uv0Scaled`, the default): the base UV times `uv_scale`, blended in UV0's
  tangent frame. Sampled at mip level 0.
- `world_xz` (`DetailUv::WorldXz { origin }`): detail UV is `(world.xz − origin) · uv_scale`,
  blended in the projection's own tangent frame (red along +X, green toward −Z). The mip
  gradient is the screen derivative of that projected UV, so the map filters before the distance
  fade reaches 0. `fade_start` and `fade_end` are meters: weight 1 at `fade_start`, weight 0 at
  `fade_end`. When `fade_end` is not past `fade_start`, the detail weight stays 1.
- `mesh_uv1` (`DetailUv::MeshUv1`): the mesh's second UV times `uv_scale`. The tangent frame
  comes from the screen-space derivatives of the world position and of that UV (red along +U,
  green up the image). Drawn by the desktop forward family's `detail_uv1` variant. A mesh
  without a second UV falls back to UV0. Sampled at mip level 0.

The whiteout blend is unchanged: detail `xy` is added, `z` is multiplied, and `z` is not scaled
by strength.

## Second set and steep faces

Both sets sample the same `detail_albedo`, `detail_normal` and detail roughness. Set B is a
world-XZ projection at `uv_scale_b`. Its weight is the product of a slope axis and a height
axis.

- `uv_scale_b` of `0, 0`, or a non-finite scale, leaves set B unsampled (the default).
- `slope_start` and `slope_width` are radians from horizontal. `height_start` and
  `height_width` are meters of world height. An axis whose start and width are both 0 stays at
  weight 1. A width of 0 is a step. A positive width is the Hermite smoothstep
  `t² (3 − 2t)` on `(value − start) / width`.
- `triplanar_slope` and `triplanar_width` blend a world projection from planar to three Geiss
  plane samples (`|N| / sum(|N|)`), each with explicit gradients. The default slope is π/2,
  which never blends, and an unauthored threshold is stored as zeros so a default material's
  uniform block stays the same bytes. A start at or above π/2 also stays planar. `mesh_uv1`
  does not triplanar-blend.

Hair materials ignore the world projection and the second set: the hair lanes keep the tip
color, and the detail maps read UV0.

## What does not sample these knobs

- The mobile forward shader has no detail maps. `FORWARD_TRIM` compiles this block out. The
  cost change on that path is zero.
- The path tracer reads detail maps on UV0 only.
- The visibility-buffer resolve samples detail at mip level 0.
- Other dedicated forward variants (lightmaps, mask decals, thin film, subsurface, material
  graphs, skinned or morphed meshes, the lite tiers, blended surfaces) read `mesh_uv1`
  materials on UV0.

This is not a content-format change. `regia_asset::DetailMapParams` is unchanged. The mesh knobs
live on `HardSurfaceFactors` and the agent methods below.

## Terrain fade

`terrain.detail` and `terrain.set_detail` edit the photoreal terrain's existing
`detail_fade_start`, `detail_fade_end` and `triplanar_auto_slope`. They do not add a second
texture set, and they do not rewrite the terrain shader. The host inserts
`TerrainSharedDraw::detail_handle()` (or `TerrainGpu::detail_handle()`) as
`TerrainDetailControl`. The draw uploads a newer generation at its next prepare and leaves
`macro_normal_strength` alone.

Generation 0 is the constructor default: fade from 60 m to 220 m, triplanar slope 0.55 radians
from up. The draw's first material upload already uses those numbers, so a prepare does not
write them again until an edit or a material install advances the generation. A material install
publishes the installed fade and slope. `TerrainDetailControl::default()` is a private handle:
reading it does not see the draw, and writing it does not upload.

`fade_start` and `fade_end` are meters in `0..=20000`, and `fade_end` is at least `fade_start`.
`triplanar_slope` is radians in `0 <= slope < π/2`.

## Agent methods

`material.detail` reads one mesh. `material.set_detail` edits it. Omitted fields keep their
value. The entity gets its own copy of the material when a field changes. Passing `origin`
without `mode` switches to `world_xz`. Passing `mode` `world_xz` without `origin` keeps the
current origin, or `[0, 0]` when there is none. A `triplanar_slope` within `1e-5` of π/2 snaps
to that constant so the uniform stays the unauthored zeros.

Parameters of `material.detail`: `entity`.

Parameters of `material.set_detail`: `entity`, `mode`, `origin`, `uv_scale`, `fade_start`,
`fade_end`, `uv_scale_b`, `slope_start`, `slope_width`, `height_start`, `height_width`,
`triplanar_slope`, `triplanar_width`, `albedo_strength`, `normal_strength`,
`roughness_strength`.

`mode` is `uv0`, `world_xz` or `mesh_uv1`. Strengths are finite and in `0..=8`. `fade_start`
and `fade_end` are finite meters in `0..=1e6`, with `fade_end` at least `fade_start`. Slope
fields are radians in `0..=π`. `height_width` is meters `>= 0`.

`terrain.detail` takes no parameters and returns `generation`, `fade_start`, `fade_end` and
`triplanar_slope`. `terrain.set_detail` takes `fade_start`, `fade_end` and `triplanar_slope`.
At least one of those three is required.

```text
material.detail { "entity": 4294967301 }
terrain.detail
terrain.set_detail { "fade_start": 40.0, "fade_end": 80.0 }
```

```json
{ "entity": 4294967301, "mode": "world_xz", "origin": [-2.0, -2.0], "fade_start": 10.0, "fade_end": 30.0 }
```

## Errors

`F0003` is the not-found code listed for `material.detail`, `material.set_detail`,
`terrain.detail` and `terrain.set_detail`. A bad number, pair or mode uses the universal
invalid-params code `F0002`, which is not repeated on the contract. `data.reason` names the cause:

| `data.reason` | When |
| --- | --- |
| `detail_bad_number` | A number is missing, non-finite, or outside its range. An empty `terrain.set_detail` uses this reason. |
| `detail_bad_pair` | `origin`, `uv_scale` or `uv_scale_b` is not two numbers, or `fade_end` is below `fade_start`. |
| `detail_bad_mode` | `mode` is not `uv0`, `world_xz` or `mesh_uv1`. |
| `detail_no_mesh` | The entity has no `MeshRenderer`. |
| `detail_no_terrain` | The app has no `TerrainDetailControl`. |

<!-- ignore-reason: fragment of a host's material setup: the material and the map extent come from the game -->
```rust,ignore
use regia_render::{DetailUv, LabMaterial};

fn near_terrain(material: &mut LabMaterial, map_min: [f32; 2], map_size: [f32; 2]) {
    material.hard_surface.detail_normal_strength = 1.0;
    material.hard_surface.detail_uv_scale = [1.0 / map_size[0], 1.0 / map_size[1]];
    material.hard_surface.detail_fade_start = 40.0;
    material.hard_surface.detail_fade_end = 180.0;
    material.hard_surface.detail_uv = DetailUv::WorldXz { origin: map_min };
}
```
