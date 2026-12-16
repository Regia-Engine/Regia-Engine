# glTF specular and sheen response

A glTF material can change how a dielectric reflects light (`KHR_materials_specular`) and can add a
soft fabric edge (`KHR_materials_sheen`). Both import into the material file, cook with the model,
and draw in the forward renderer and the path tracer. `KHR_materials_ior` and
`KHR_materials_iridescence` (the thin film) keep working beside them.

## Specular

The extension sets the dielectric's reflectance from two factors and the material's IOR:

```text
F0  = min(((ior − 1) / (ior + 1))² · specularColorFactor, 1) · specularFactor
F90 = specularFactor
```

An IOR of 1.5 with the default factors gives the usual F0 of 0.04. `specularFactor` 0.4 gives F0
0.016 and a grazing reflectance of 0.4. A factor of 0 removes the dielectric reflection; a factor or a
colour above 1 strengthens it (F0 never goes above 1). A metal keeps its own response: its F0 is the
base colour and its F90 is 1, whatever the specular block says. Between the two, `metallic` blends
the weight.

The renderer draws this as a weight on the whole specular response: the direct lobe, the
split-sum environment term (its scale and bias), the diffuse light the lobe takes away, and the
multi-scatter energy all use the same weight. A material without a `specular` block is drawn exactly
as before.

| `.material.ron` field | glTF | Default |
|---|---|---|
| `specular.factor` | `specularFactor` | 1 |
| `specular.color` | `specularColorFactor` | white |
| `specular.factor_map` | `specularTexture` (alpha) | none |
| `specular.color_map` | `specularColorTexture` (sRGB) | none |

## Sheen

| `.material.ron` field | glTF | Default |
|---|---|---|
| `sheen.color` | `sheenColorFactor` | black (no sheen) |
| `sheen.roughness` | `sheenRoughnessFactor` | 0 (drawn at 0.07 or more) |
| `sheen.color_map` | `sheenColorTexture` (sRGB) | none |
| `sheen.roughness_map` | `sheenRoughnessTexture` (alpha) | none |

A black colour is no sheen. The lobe is the Charlie distribution with Ashikhmin's visibility; the
base layers under it keep `1 − max(colour) · E` of the light so the surface never gains energy. The
path tracer draws the same lobe, so a controlled-light comparison between the two agrees.

## What is not drawn yet

- **Maps.** The factors are what draws. A specular, specular-colour, sheen-colour or
  sheen-roughness map is imported, cooked and listed as a dependency, but no shader samples it.
  `map_unsampled` says when one is present.
- **Skin, eye and emissive models**, **material graphs**, **transmissive materials** and **glass
  draws** derive their own specular or take the IOR reflectance: the authored specular is not
  applied there (`unsupported` names why).
- **The Mobile lite shader** and the translucent shadow pass keep the IOR reflectance.
- **Adreno Android phones.** The forward shader there is trimmed to a size the Adreno compiler
  links, and the trim leaves the authored specular out (ADR-14924): `unsupported` is
  `adreno_forward_trim` and `active` is false while the process runs with that workaround.

## Looking at it

`material.shading { entity }` and `material.thin_film { entity }` both return `response`:

```json
{
  "specular": { "authored": true, "active": true, "unsupported": null, "factor": 0.4,
                "color": [1, 1, 1], "dielectric_f0": [0.016, 0.016, 0.016],
                "dielectric_f90": 0.4, "map_unsampled": false },
  "sheen": { "authored": false, "active": false, "color": [0, 0, 0], "roughness": 0,
             "map_unsampled": false }
}
```

`authored` says the file set the block; `active` says the draw uses it. `dielectric_f0` and
`dielectric_f90` are the reflectance the factors resolve to at the material's IOR (the value a
Khronos reference computes). See [thin film](thin-film.md) for the film itself and
[shading models](shading-models.md) for the per-entity sheen component.

## File format

`.material.ron` is version 8 (`specular` and `sheen` are new, optional blocks) and the cooked
material is version 9. A version 7 file loads with no blocks; `regia upgrade-project` rewrites it.
See [Changing a content format](../changing-a-content-format.md).
