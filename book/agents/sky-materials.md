# Sky materials: emission only, unfogged, the sky layer

Three switches for surfaces that nothing lights and the fog must not reach: stars, a moon or planet disc, a sun
disc, cloud sprites, a far-off marker (ADR-10908, partner requests R36 and R44). Each one defaults to the behavior
from before, so an existing scene draws the same frame.

| Switch | Where | What it does |
|---|---|---|
| `ShadingModel::Emissive` | `MaterialShading::emissive()` on the entity (or `FrameRenderer::set_material_shading`) | No light at all: no sun, shadows, clusters, probes or reflections. The colour is the emission (`emissive` × `emissive_intensity` × the emissive map), then the fog, then the exposure, like any surface. |
| `LabMaterial::fog` | the material, `true` by default | `false`: the view's media leave the surface alone. That covers the distance and height fog, the aerial perspective and the falling rain's extinction. The surface is still exposed and tonemapped. |
| `LabMaterial::sky_layer` | the material, `false` by default | `true` on a blended material: draw it right after the sky background and before every other blended draw, only where no opaque surface is, in submission order. It never writes depth. |

`unlit` differs from all three. It skips the lighting, the fog and the exposure too, and writes the base colour as
a display value.

## A star field, a sun disc and clouds

<!-- ignore-reason: needs a host's meshes and images and a running app -->
```rust,ignore
let star = CpuMaterial {
    fog: false,                // the fog never reaches the stars
    sky_layer: true,           // behind everything, only where the sky shows
    alpha_mode: ALPHA_BLEND,
    base_color: [1.0, 1.0, 1.0, 1.0],
    albedo: Some(stars_alpha), // the coverage: base alpha × albedo alpha
    emissive: [1.0; 3],
    emissive_intensity: 40.0,  // cd/m²: exposed like any emitter
    emissive_map: Some(stars),
    ..CpuMaterial::default()
};
commands.spawn((Transform::IDENTITY, MeshRenderer::new(quads, Arc::new(star)), MaterialShading::emissive()));
```

The sky layer keeps submission order, so spawn the stars before the moon and the moon before the clouds. Sky-layer
draws are not sorted back to front. The order is yours.

## How the sky layer works

The layer's draws use the ordinary blend pipelines. The frame collapses the viewport's depth range onto the far
plane for them, so every fragment lands at depth 1. The blended depth test (`LessEqual`, no write) then passes only
where the depth buffer still holds the clear, which is where no opaque surface was drawn. The terrain covers a sky
sprite wherever the terrain stands, even when the sprite's mesh is nearer the camera.

Rules:

- **Blended materials only** (`ALPHA_BLEND`, `ALPHA_PREMULTIPLIED`, `ALPHA_ADDITIVE`). An opaque, masked or
  transmissive material with `sky_layer: true` draws as before and is counted in `SkyLayerStats::ignored`.
- **Inside the near and far planes.** The mesh is clipped like any other. Keep sky meshes camera-relative and inside
  `far`.
- **No shadows, no depth, no motion vectors.** The layer draws after the sky background and under every other
  blended draw, including the transparency pass, glass and refraction. Glass refracts the sky layer behind it.

## Fog off

`fog: false` removes the media term from the forward shader for that material: the fog or aerial perspective and the
rain's constant extinction. It does not affect the froxel volumetric fog. That fog is composited over the frame by
depth, and the sky layer sits at the far plane, so a volumetric fog frame still hazes it. Turn the volumetric fog off
for an airless world.

An airless world can now fade its ground to its own colour while the sky stays black. Give the ground the fog and
the sky dome and sprites `fog: false`. Before this switch the fog had to thin with height to keep the sky black.

## Cost

The emission-only model skips the whole light evaluation, the shader's biggest block, in a branch that is uniform per
draw. No new pipeline is built, so a warmed renderer draws these materials without compiling anything. The Mobile
lite shader returns right after the emissive sample in the lit view; debug views reach their shared override. A partner game measured the full lit shader on their sky sprites at 1.16
ms of a 4K frame on an RTX 5090, against 0.28 ms without them. That measurement is theirs. Re-run it with the
emissive model as their check.

## Agent protocol

- `material.shading { entity }` reports `model: "emissive"`, plus the material's `fog` and `sky_layer` switches.
  Without an entity it lists the shaded entities and the renderer's counts: `renderer.sky_layer: { drawn, ignored }`
  for the last main-view frame.
- `material.set_shading { entity, model: "emissive" }` sets the model. The `fog` and `sky_layer` switches belong to
  the shared material `Arc` and are set in code.

```json
{ "method": "material.set_shading", "params": { "entity": 4294967301, "model": "emissive" } }
→ { "before": { "model": "standard", … }, "after": { "model": "emissive", "fog": false, "sky_layer": true, … } }
```

Check it worked:

1. `seeing.screenshot` with and without the fog. The `fog: false` sprites read the same in both.
2. `material.shading {}`: `renderer.sky_layer.drawn` is the number of visible sky sprites, and `ignored` is `0`.
3. Move the camera so terrain passes in front of a sprite: the terrain covers it.

Errors are those of `material.shading` and `material.set_shading` ([Shading models](shading-models.md)).

## Known limits

- The reference path tracer (`regia_pt`) ignores `fog`, `sky_layer` and the emissive model.
- `.material.ron` does not store these switches yet (no format change). Set them in code.
