# Plant light (agents)

ADR-16503. Plants can carry a crown sky, a shaped leaf card and a two-sided leaf light. All of it
is off unless a graph or a call asks for it, so a plant that never sets these keeps the mesh,
the wind layout and the foliage surface it had before.

## Graph settings

`plant.leaves` (one value for the node, not per choice):

| Setting | Default | Range | What it does |
|---|---|---|---|
| `card_shape` | `quad` | `quad`, `bough`, `frond`, `grass` | `quad` is the flat four-vertex card. The other three build one card per site and record that card as one leaf group, so a later LOD thin does not split it. An unknown name is `quad`. |
| `fold` | `0` | −4..=4 | Fold of a shaped card about its length. `0` stays flat. Ignored on `quad`. |
| `curl` | `0` | −4..=4 | Curl along the length. `0` stays straight. Ignored on `quad`. |
| `twist` | `0` | −4..=4 | Twist about the length, radians at the tip. Ignored on `quad`. |
| `cross_plane` | `0` | −4..=4 | Extra crossed plane on a `bough`. `0` omits it. |
| `face_out` | `0` | −4..=4 | On a shaped card, blend the face toward the outside of the plant. `0` keeps the orientation the node already chose. |
| `card_segments` | `0` | 0..=8 | Length segments of a shaped card. `0` uses the shape's own default (a short bough, four frond rows, four grass blades). |

`plant.export`:

| Setting | Default | What it does |
|---|---|---|
| `crown_light` | `false` | Bake per-vertex sky visibility and crown normals. Vertex color alpha is the sky (1 is open sky). Leaf rgb is a green-biased occlusion; bark rgb is a scalar occlusion. Leaf normals bend toward the canopy hull only when the blend is on. |

With `crown_light` off, no `COLOR_0` is written and the plant-wind layout stays 1. Shaped cards
write the card's local height as `_WIND.w` (0 at the base, 1 at the tip). Quad cards still write 1.

## `wind.apply_preset`

EditScene. Inserts a wind field when the app has none.

```text
wind.apply_preset { "name": "trade" }
```

`trade` sets `mean_m_per_s` to `[6, 0]` (the scene lines world +X up with the trade) and
`gustiness` to `0.08`, which is below the default `0.15`, so gust fronts arrive more slowly. The
seed, the gust fronts already in flight and `gustiness_override` are left alone, so a weather pin
still wins. Any other name, and a call with no name, is `unknown_preset`.

```text
→ { "name": "trade", "mean_m_per_s": [6.0, 0.0], "gustiness": 0.08, "inserted": true }
```

A steady mean plus the gust factor never rests: the factor stays in 0.4..=1. Palms and broad-leaf
shrubs that should keep moving use `FoliageSway::trade_palm` (8 m) and `FoliageSway::trade_shrub`
(2.5 m). `FoliageSway::default` is unchanged.

## `foliage.leaf_shade`

Read-only. Sky and two-sided light for a mesh the caller passes in. It does not touch the world.

```text
foliage.leaf_shade { "positions": [[0, 0, 0], [1, 0, 0], [0, 1, 0]], "indices": [0, 1, 2] }
```

| Parameter | Default | Range | Meaning |
|---|---|---|---|
| `positions` | required | at most 4096 `[x, y, z]`, finite, within ±1e6 | Empty is a full-sky probe on a +Y card. |
| `indices` | none | a multiple of 3, at most 12288, each index into `positions` | No indices means no leaf area, so the sky is 1. |
| `light` | `[0, 1, 0]` | 3 finite numbers within ±1e6 | Direction toward the light. A zero vector uses the default. |
| `view` | `[0, 0, 1]` | 3 finite numbers within ±1e6 | View direction. A zero vector uses the default. |
| `puff` | `0` | −4..=4 | Card puff. `0` does not move the sample offset. |
| `ao_strength` | `0.7` | 0..=4 | Crown occlusion strength used by the bake. |
| `normal_blend` | `0.55` | 0..=4 | How far leaf normals bend toward the crown hull. |

The result is `{ sky_min, sky_max, front: { reflected, through }, back: { reflected, through }, puff_delta }`.
`front` is the first triangle's geometric normal (or +Y when there is no triangle) against `light`.
`back` is the opposite face. `reflected` is light off the face toward the viewer; `through` is light
that shines through from the far side. `puff_delta` is how far the offset `[1, 0, 0]` moves under
`puff` on that normal.

A mesh over the caps, or an index list that is not a triangle list into `positions`, is
`foliage_bad_mesh`. A missing `positions`, a non-object, or a value of the wrong type is `F0002`.

## Leaf surface

The forward foliage material can use `FOLIAGE_LEAF_SURFACE` with the existing sway vertex stage.
`FoliageSway::apply_leaf_light(puff, strength)` writes the puff into graph slot 14 `z` and the
two-sided strength into `w` (default puff `0.45`, strength `1` when a look turns them on; a
non-finite value stores 0; both clamp to 0..=4). While both are 0 the surface matches the standard
foliage surface. The puff tips the shading normal; it does not move vertices, and the shadow pass
does not run this surface, so a shadow does not shear the card. A mesh that uses this surface is
drawn on the forward path.

## Errors

| Code | When |
|---|---|
| `unknown_preset` | `wind.apply_preset` was given a name other than `trade`, or no name. |
| `foliage_bad_mesh` | `foliage.leaf_shade` was given too many vertices, or indices that are not a triangle list into those vertices. |
