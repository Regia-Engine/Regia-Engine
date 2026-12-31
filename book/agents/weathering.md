# Weathering and bent normals

A material can carry a weathering mask that says where it wears: paint rubs off to bare metal on edges, grime
collects in cavities and dust settles on top. Three scalars say how far that has gone, and a game can move them
while it runs, per entity. A material can also carry a bent-normal map, which stops recesses and crevices from
reflecting light that never reaches them.

This is authored wear that a mask places. For rain and snow, see [Rain, snow and wet surfaces](weather-precipitation.md). The `edge_wear` block
under `hard_surface` is a separate, fixed look that needs no mask.

## What it does

The forward shader lays three layers over the base color, roughness and metalness. The weight of a layer is its
mask channel times its scalar:

| Layer | Weight | What shows |
|---|---|---|
| Bare metal | mask R (edge wear) × `wear` | `metal_color`, `worn_roughness`, metallic 1 |
| Grime | mask G (cavity dirt) × `dirt` | `grime_color`, `grime_roughness`, metallic 0 |
| Dust | mask B (dust) × `age` | `dust_color`, `dust_roughness`, metallic 0 |

The layers go on in that order, so dust covers grime and grime covers bare metal. Mask alpha is reserved and ignored. The mask
is linear 8-bit data. With all three scalars at 0 the surface is the authored one.

| Field | Default |
|---|---|
| `wear`, `dirt`, `age` | 0; range 0..=1 |
| `metal_color`, `grime_color`, `dust_color` (linear RGB) | `[0.56, 0.57, 0.58]`, `[0.03, 0.025, 0.02]`, `[0.35, 0.3, 0.24]` |
| `worn_roughness`, `grime_roughness`, `dust_roughness` | 0.35, 0.85, 0.95 |

The scalars on the material are the starting point. The `regia_render::Weathering` component on an entity replaces
all three for that entity, so entities that share a material age apart. It is a reflected component: the inspector
shows it as three sliders, a level saves it, and scripts can write it. The result depends only on the mask and the
scalars, with no hidden state or randomness.

### Bent normals

`bent_normal_map` is a tangent-space map with +Y up, like the normal map: the average direction in which the point
is open. With it, specular occlusion compares the reflection lobe with a cone around the bent normal. The occlusion
map sets how wide the cone is, so give a material both maps; without an occlusion map the cone is a full hemisphere.
Without a bent normal, specular occlusion is exactly what it was. The map works with or without a weathering mask. It
needs mesh tangents, like the normal map; a mesh without them keeps the plain occlusion.

## What it costs

A material with neither map costs nothing: it keeps its pipelines, its place in the GPU-driven batches and its
bytes. A material with either map draws through the `WEATHERING` variant of the forward shader, from the CPU color loop,
with its own group 3, and leaves the visibility buffer. Its depth prepass and shadows stay where they were.

Changing a scalar writes one small uniform block. It creates no pipeline, texture or bind group. An
entity's block is made the first time the entity is drawn with its own scalars. Setting the scalars to 0 keeps the variant, so
fading weathering in never swaps a pipeline.

Frame warms build the variant. A weathered material first drawn mid-play keeps the plain surface until the variant
is built, so a first use never stalls a frame (`fallback` counts those draws).

## Surfaces that do not take it

These draw as if the material had neither map, and the frame counts them in `renderer.unsupported`:

- a material graph, whose code owns the surface;
- a transmissive material;
- a material that draws a thin film;
- a material that draws silhouette parallax, whose displaced depth only its own variant matches;
- an entity with mask decals;
- a lightmap receiver;
- a subsurface material, when the render profile asks for scattering;
- an x-ray override;
- an opaque or masked draw on a Mobile lite tier. A blended draw keeps the weathering there.

`material.get_weathering` names the first three, which the material alone decides, in `unsupported`. The rest depend
on the entity or the frame, so only the count shows them.

## What it does not do

- Screen-space reflections, baked light and the reference path tracer read the unweathered surface.
- Detail maps set to the second UV set read the first one on a weathered surface.
- The mask and the bent normal use the material's first UV set, with its transform.
- Wear does not change geometry, the normal map, collision or gameplay.

## Names

| Where | Name |
|---|---|
| Component | `regia_render::Weathering { wear, dirt, age }` |
| Material fields | `LabMaterial::{weathering, weathering_mask, bent_normal_map}` |
| Authored blocks | `weathering` and `bent_normal_map` in `.material.ron` v9 ([Materials](../user-guide/materials.md)) |
| glTF import | the material's `extras.regia_weathering` and `extras.regia_bent_normal` ([glTF extensions](../user-guide/gltf-extensions.md)) |
| Renderer counts | `FrameRenderer::weathering_stats` |
| Shader axis | `WEATHERING` (`FORWARD_AXES`) |
| Agent | `material.get_weathering`, `material.set_weathering` |

## Agent methods

`material.get_weathering { entity }` returns
`{ entity, wear, dirt, age, overridden, active, unsupported, material, mask, worn, bent_normal, renderer }`.

- `wear`, `dirt` and `age` are what the entity shows. `overridden` is true when they come from its own
  component; `material` holds the material's own three.
- `active` is true when the material has a mask and nothing in the material rules weathering out. When something
  does, `unsupported` is `material_graph`, `transmissive` or `thin_film`.
- `mask` is the mask's `[width, height]`, or `null`. `worn` is the look of the three layers.
- `bent_normal` is `{ map, active, has_occlusion_map }`; `map` is `[width, height]` or `null`.
- `renderer` is `{ materials, instances, gpu_entries, drawn, fallback, unsupported, blocks_created, block_writes }`
  from the renderer, or `null` without one.

`material.set_weathering { entity, wear?, dirt?, age?, remove? }` sets the entity's own scalars and returns
`{ entity, before, after }`, each without `renderer`. An omitted field keeps the value the entity shows now.
`remove: true` drops the component, so the entity shows its material's scalars again; send it alone. The material
is never copied or changed.

Errors: `F0002` for a value outside 0..=1, a value that is not a number, or `remove` sent with a scalar; `F0003`
when the entity has no `MeshRenderer`. A rejected call changes nothing.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
material.get_weathering {"entity": 4294967301}
material.set_weathering {"entity": 4294967301, "wear": 0.6, "dirt": 0.3}
```
