# Bake cost estimates

Before a lightmap or GI bake, the editor estimates what the bake costs for each static mesh of the open
level, so you see what is expensive before waiting for a bake (ADR-13247). A bake whose estimate is above
its budget is refused with advice. A dry run is never refused: it writes nothing.

## In the editor

- **Lightmaps panel.** With the Source field empty (the bake reads the open level), the line under the
  settings reads `Estimate: <texels> texels, <MiB> MiB of <budget> MiB`. Open it for the costliest objects,
  each with its texels and memory. **Bake** above the budget fails with `lightmap_over_budget` and the
  advice; **Lay out** (the dry run) is not refused.
- **Bake panel** (baked GI). Under the probe count, `Estimate: <probes> probes, <MiB> MiB of <budget> MiB`,
  with each static mesh's share of the probes. **Bake** above the budget fails with `bake_over_budget`;
  **Dry run** is not refused.
- **Edit ▸ Preferences… ▸ Baking** holds the two budgets.

The estimates are computed again when the level is edited, or when the density, encoding, volume or budget
changes, not every frame.

## How the estimate is made

- **Lightmaps.** The meshes are the static ones (`GiMobility::Static` with a `MeshSource`), built-in
  shapes included. A mesh with `LightmapSurface { receive: false }` costs nothing. An object's surface is the
  surface of its world bounding box: exact for a box, and an upper bound for most shapes inside it. Its
  texels are that surface times the square of the density (texels per metre) times its
  `LightmapSurface::density_scale`. Its memory is one square rect of those texels in the bake's texel
  encoding (`rgb9e5`: 4 bytes a texel; `bc6h`, `astc_hdr`: 16 bytes per 4 × 4 block). Atlas padding and
  packing waste are not counted.
- **GI.** A box's probes are `x × y × z` at its probe spacing; the volume's are the sum over the Bake panel's boxes.
  Each probe takes 152 bytes in the runtime: an
  8-byte meta record, five 16-byte SH records and a 4 × 4 moment map of 4-byte texels. Each box adds one
  48-byte brick. GI has no per-object texels. An object's row instead counts the probes inside its world
  bounds: the part of the volume it fills. Built-in shapes are left out, as the GI bake leaves them out.

## Preferences

| Key | Kind | Default | Meaning |
|---|---|---|---|
| `bake.lightmap_budget_mb` | int, 1..=65536 | `256` | Lightmap memory budget, MiB. |
| `bake.gi_budget_mb` | int, 1..=4096 | `256` | GI volume memory budget, MiB. |

```json
{ "values": { "bake.lightmap_budget_mb": 512 } }
```

## The advice

An over-budget refusal says how far over the estimate is. It gives the setting that fits: for lightmaps, the
density (texels scale with its square); for GI, the probe spacing (probes scale with the inverse of its
cube). That first guess is then checked against the same estimate and stepped (density down by a tenth,
spacing up by 5 cm or more) until it fits, because each object's rect and each axis's probe count round up.
It also names the three costliest objects. For lightmaps, it suggests a `LightmapSurface`
`density_scale` below 1 on the largest objects. For GI, it suggests shrinking the volume. Either way you can
raise the budget instead.

## `editor.bake_estimate`

| Param | Kind | Meaning |
|---|---|---|
| `kind` | string, optional | `"lightmap"` or `"gi"`; omitted returns both. |
| `density` | number, optional | Lightmap texels per metre instead of the Lightmaps panel's. |
| `spacing` | number, optional | GI probe spacing, metres, instead of the Bake panel's. |

The result has a `lightmap` part, a `gi` part, or both:

| Key | Meaning |
|---|---|
| `texels` / `probes` | Lightmap texels over every object, or the volume's probes. |
| `bytes` | The estimated memory, bytes. |
| `budget_bytes` | The budget preference, bytes. |
| `over_budget` | `bytes` is above `budget_bytes`: a bake would be refused. |
| `advice` | The refusal's advice, or null when it fits. |
| `density`, `fitting_density` | Lightmap: the density estimated, and the density that fits the budget (the same density when it fits). |
| `spacing`, `fitting_spacing` | GI: the spacing estimated, and the spacing that fits the budget (the same spacing when it fits). |
| `object_count` | How many static meshes the estimate covers. |
| `truncated` | More than 500 objects: `objects` lists the costliest 500. |
| `objects` | `{ entity, name, texels \| probes, bytes }`, largest memory first. |

```json
{ "kind": "lightmap", "density": 16 }
→ { "lightmap": { "texels": 1310720, "bytes": 5244928, "budget_bytes": 268435456,
    "over_budget": false, "advice": null, "density": 16, "fitting_density": 16,
    "object_count": 2, "truncated": false,
    "objects": [{ "entity": 4294967301, "name": "Floor", "texels": 1290240, "bytes": 5161984 },
                { "entity": 4294967302, "name": "Crate", "texels": 20480, "bytes": 82944 }] } }
```

## Refusals

| Code | Method | When |
|---|---|---|
| `bake_estimate_bad_params` | `editor.bake_estimate` | `kind` is not `"lightmap"` or `"gi"`, or `density` or `spacing` is not a positive number. |
| `lightmap_over_budget` | `editor.lightmap_bake` (`data.bake_error`) | A bake (not a dry run) of the open level is estimated above `bake.lightmap_budget_mb`. |
| `bake_over_budget` | `editor.bake_start` (`data.bake_error`) | A bake (not a dry run) is estimated above `bake.gi_budget_mb`. |

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.bake_estimate
```
