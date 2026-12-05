# Detail maps on a world projection (`DetailUv`)

`HardSurfaceFactors::detail_uv` (ADR-11442, partner request R32) chooses where a mesh material's
detail maps (`detail_albedo`, `detail_normal`, the detail roughness and mask) are addressed. The
albedo and normal map stay on UV0 either way.

- `DetailUv::Uv0Scaled` (the default): the base UV times `detail_uv_scale`, blended in UV0's tangent
  frame. Every material drew this way before.
- `DetailUv::WorldXz { origin }`: detail UV = `(world.xz − origin) · detail_uv_scale`, blended in the
  projection's own tangent frame: red along +X, green toward −Z (up the image, the glTF convention,
  with `v` growing along +Z). The base normal, UV0's normal map included, is expressed in that frame
  and the detail joins it with the same whiteout blend (`n.xy` added, `n.z` multiplied).

The second mode is for a heightfield's detail normal on mesh chunks whose UV0 addresses a per-tile
atlas: the atlas UV rotates and mirrors per tile, so a detail normal on UV0 (or on UV0's tangents)
would turn its slopes with every tile. On a heightfield mesh, the second UV a game would give it,
`(column / (width − 1), row / (depth − 1))`, equals the world projection with `origin` at the map's
−X/−Z corner and `detail_uv_scale = [1 / world_width, 1 / world_depth]`, so no second vertex stream
is needed.

<!-- ignore-reason: fragment of a host's material setup: the material, the heightfield normal texture and the map extent come from the game -->
```rust,ignore
use regia_render::{DetailUv, LabMaterial, LabTexture};

fn near_terrain(material: &mut LabMaterial, heightfield_normal: LabTexture, map_min: [f32; 2], map_size: [f32; 2]) {
    material.detail_normal = Some(heightfield_normal); // RGBA8, alpha = detail mask (255 = full)
    material.hard_surface.detail_normal_strength = 1.0;
    material.hard_surface.detail_uv_scale = [1.0 / map_size[0], 1.0 / map_size[1]];
    material.hard_surface.detail_uv = DetailUv::WorldXz { origin: map_min };
}
```

All three detail strengths at 0 still skip the detail samples, so set
`detail_normal_strength` as well as the texture.

## Why not a second vertex stream

A literal `DetailUv::MeshUv1` would read `MeshUv1` on standard materials, which today only a
material graph's pipeline binds (a second vertex buffer and the `MATERIAL_GRAPH_UV1` permutation).
Giving every standard forward path (per-object, GPU-driven, instanced, visibility buffer, glass,
mask decals) that stream is a new pipeline axis. The world projection covers the heightfield case
exactly without one; ADR-11442 records the choice. A mesh whose second UV is not a planar
projection still needs a material graph that reads `TexCoord1`.

## Limits

- In `WorldXz` mode the detail distance fade (`detail_fade_start` / `detail_fade_end`) does not
  apply: its uniform lanes carry the origin.
- The mobile forward shader has no detail maps in either mode. The path tracer reads detail maps on
  UV0 only.
- The material constant's `alpha.w` bit 19 (`DETAIL_WORLD_XZ_FLAG`) selects the mode.

## Agent surface

No new method: the mode is part of the host's `LabMaterial`. Check it with `seeing.screenshot` of
the near chunks: a detail normal on `WorldXz` keeps one light direction across tile borders where
the atlas UV turns. `crates/regia_render/tests/partner_render_looks.rs`
(`a_world_xz_detail_normal_keeps_its_slopes_when_uv0_turns`) renders a uniform detail tilt on two
quads whose UV0 differs by a quarter turn: the UV0 mode changes the lit colour, the world mode does
not.
