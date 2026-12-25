# Seasons (agents)

`regia_framework::season` is one driver for foliage colour, leaf density and leaf fall, with a bare
winter tree (ADR-2449). It is opt-in: add `SeasonPlugin`, mark meshes with `SeasonalFoliage { kind }`.
A scene that never sets a season stays at summer and nothing changes.

The time of year is a fraction of the year: spring 0.0, summer 0.25, autumn 0.5, winter 0.75, wrapping.
For each foliage kind the look is interpolated between the four anchors (eased inside each quarter):

| Kind | Autumn | Winter |
|---|---|---|
| `broadleaf` | tint toward orange, density 0.6 | bare (density 0, leaf fall 1) |
| `evergreen` | nearly unchanged | slightly cool, density 0.95 |
| `grass` | straw tint, density 0.8 | pale and thin, density 0.55 |

A look has a `tint` (the multiply used when the key has no reference colour), a `density` (1 full crown, 0 bare) and `leaf_fall`
(1 minus density). The system swaps each `SeasonalFoliage` mesh's material for a tinted copy, shared by
all meshes with the same original (one allocation per material per season change), and restores the
original in summer. An alpha-masked material's alpha is scaled so the leaf cards shrink with the density
and vanish at zero, in the main pass and in the alpha-tested shadows; a blended one fades; an opaque one
(bark) only takes the tint.

Hosts that scatter instances themselves call `leaf_present(instance_hash, density)`: the instances that
drop out are a fixed subset in every run, and the set thins monotonically as the density falls.

| Method | Permission | What it does |
|---|---|---|
| `scene.season` | edit_scene | Read the season (no params), or set it. |

Params: `season` (`spring`, `summer`, `autumn`, `winter`) or `year_fraction` (0..1), not both;
`rate_per_s` (year fractions per second of game time, 0 holds still; the season then turns by itself, one
step of the game clock per frame); `hold_summer` (kinds to keep at their summer look).

```json
{ "season": "winter", "hold_summer": ["evergreen"] }
→ { "before": { "season": "summer", ... },
    "after": { "year_fraction": 0.75, "season": "winter", "rate_per_s": 0.0,
               "looks": { "broadleaf": { "tint": [1.5, 0.9, 0.5], "density": 0.0, "leaf_fall": 1.0,
                                         "held_at_summer": false }, ... },
               "seasonal_meshes": 1200 } }
```

`UNSUPPORTED` (`F0016`) without `SeasonPlugin`. `F0002` with `data.reason`: `season_both_time_and_name`,
`season_unknown_name`, `season_unknown_kind`.

A built-in key also stores a reference leaf colour. The applied colour is then a rank-one map that
keeps Rec. 709 luminance (ADR-16411): `b · max(x + (c' − s) · (u · x), 0)` with `u = s / |s|²` and
`c'` the target hue scaled so `Y(c') = Y(s)`. The tint numbers above stay readable and are what a
key without a reference still multiplies. A flat material bakes the map into `base_color`. A
material with a colour texture carries the map and the foliage shader runs it on the sampled
colour, about six multiply-adds per pixel. Summer's target is the reference, so that anchor
changes nothing. Autumn broadleaf's target is a real orange (`R/G` about 2.2) at the reference
leaf's luminance.

| Method | Permission | What it does |
|---|---|---|
| `season.state` | read | Read the season and whether each kind multiplies or remaps. |

`kind` (`broadleaf`, `evergreen` or `grass`) limits the reply to one kind. An empty object reads
every kind. The call does not change the season. `mode` is `remap` whenever the look carries a
map, including the identity summer, and `multiply` when it does not (a neutral look, or a kind
held at summer). `reference` and `target` are the authored colours, not the luminance-matched
`c'`. `brightness` defaults to 1.

```json
{ "kind": "broadleaf" }
→ { "year_fraction": 0.5, "season": "autumn",
    "looks": { "broadleaf": { "mode": "remap", "tint": [2.2, 0.95, 0.38], "density": 0.6,
                              "leaf_fall": 0.4, "held_at_summer": false,
                              "reference": [0.10, 0.25, 0.05], "target": [0.374, 0.170, 0.034],
                              "brightness": 1.0 } } }
```

`F0016` without `SeasonPlugin`. `F0002` with `data.reason` `season_unknown_kind`.

`terrain.set_scatter`'s `class_season` object `{ density, tint }` stays a multiply. Optional
`reference` and `target` (both, or neither) plus `brightness` (default 1) store the map on that
class. A `{ kind }` object takes the built-in look, map included. No content-format version
changes.
