# Impostor switch check

`scatter.impostor_check` scores the handoff from a tree's full mesh to its impostor card.
The question is which picture is the mesh: at the fade, the impostor should still read as
the same tree.

The call is read-only and heavy. It bakes on the CPU. It does not draw a terrain frame and
it does not change the engine's impostor grid, which stays 8.

## What it draws

The stand-ins are `broadleaf`, `conifer` and `shrub` (the understory bush). Canopy trees use
the default forest canopy fade. The shrub uses the understory fade.

Each picture is a square. The tree's bounding sphere fills 0.72 of the height. The mesh is a
closest-hit ray cast of the LOD 0 triangles. The impostor is the same three-capture blend the
impostor shader uses (mip 0), with each part's base colour baked into the card and a white
draw tint. Both pictures share one directional key, `0.18 + 0.82 * max(n · light, 0)`, and
the same background. The score is the mean of LDR-FLIP (`regia_render::compare::flip`), mesh
as the reference. Lower is closer.

Twelve directions are scored at the fade start and at the fade end: four on a capture, four
between captures (equal barycentric weights), and four low on the horizon. The fade end is
the switch distance.

The runtime handoff is a dither. The cross-fade score instead composites the two pictures
with the linear band `imp_band` while the camera moves from a between-capture view to a low
view, at the reference field of view, over 32 fixed steps. It reports the largest per-step
change of mean linear luminance and of coverage (blended alpha at least 0.5). A hard cut at
the midpoint has to step past that tree's luminance cap. Coverage stays under 0.001 for both
the linear band and the hard cut: at this field of view the silhouettes agree, and the
measured coverage step is two pixels of the 64² picture.

## Parameters

| Name | Meaning |
|---|---|
| `tree` | `broadleaf`, `conifer`, `shrub`, or `all` (default `all`) |
| `grid` | Captures per side, whole number 2..=16 (default 8). Does not change the engine default. |
| `cell` | Pixels per capture, a power of two in 8..=128 (default 32) |
| `image` | Square side in pixels, whole number 8..=64 (default 64) |

A whole JSON number such as `8.0` is accepted. `8.5` is not.

`gated` is true only for grid 8, cell 32 and image 64. `within_bound` is true only when the
call is gated and every tree's worst FLIP mean stays at or under 0.050, its luminance step
stays at or under that tree's cap (broadleaf 0.0000064, conifer 0.0000074, shrub 0.0000032),
and its coverage step stays at or under 0.001. A one-cell capture shift has to add at least
0.003 to that same tree's FLIP mean. ADR-16493 records the measurement. `measured` is true.

The reply also names `metric` (`flip`), `bound`, per-tree `flip_fade_start`, `flip_fade_end`,
`atlas_bytes`, `bake_secs`, `crossfade_luma_step`, `crossfade_coverage_step`, and
`recommendation`. `recommendation.default_grid` stays 8. `hero_grid` is 12 only when that
grid's worst switch FLIP is at least 20% below grid 8 and its atlas is at most 3 times as
large; otherwise it is null. The four-grid study (8, 10, 12, 16) is not a parameter of this
call.

A small call of `scatter.impostor_check`, the same params the contract example uses:

```json
{"tree":"shrub","grid":4,"cell":8,"image":16}
```

```sh
regia agent call scatter.impostor_check '{"tree":"shrub","grid":4,"cell":8,"image":16}'
```

That call is not gated.

## Errors

| Code | When |
|---|---|
| `impostor_tree` | `tree` is missing a string name, or the name is not one of the four above |
| `impostor_grid` | `grid` is not a whole number in 2..=16 |
| `impostor_cell` | `cell` is not a power of two in 8..=128 |
| `impostor_image` | `image` is not a whole number in 8..=64 |

Each error uses JSON-RPC invalid params and names the parameter in `data.param`.

## Card test

The GPU proof renders the same pair in a compute shader and scores it with the same FLIP
bound. It skips when no adapter is present. `REGIA_GPU_STRICT=1` turns that skip into a
failure. `REGIA_IMPOSTOR_BROKEN_MUST_PASS=1` requires a one-cell capture shift to stay under
the bound, which is the deliberately broken impostor and must fail.
