# Spatial acoustics

Sound that follows the world (`docs/specs/16-audio.md` § 3g, ADR-11235): a creek is a line you hear
from its nearest point, a boulder between you and the creek dulls and thins it without killing it,
and a cave sounds confined. Four methods cover it. All need `regia_audio::AudioPlugin`; the mixer
hears the results only while `regia_audio::AcousticsPlugin` runs (`audio.acoustics_info` reports
`installed: false` without its resource).

## `audio.acoustics_info`

The tier, its budget, what the last frame did, the room around player 0, every occluded emitter
and every line or area source.

```json
{ "method": "audio.acoustics_info", "params": {} }
```

Result fields:

- `tier`: `off`, `phone`, `deck` or `desktop`; `enabled`; `geometry` (a scene is installed).
- `budget`: `occlusion`, `rays_per_emitter`, `edge_directions`, `queries_per_frame`,
  `max_occluded_emitters`, `room`, `room_directions`, `room_rays_per_frame`, `early_reflections`,
  `room_ir`, `extended`, `extended_taps`.
- `frame`: `occlusion_queries` (never above `queries_per_frame`), `occluded_emitters`,
  `blocked_emitters`, `room_rays`, `extended_sources`, `extended_segments`, `room_ir_builds`.
- `room`: `enclosure` (0 open sky .. 1 closed), `volume_m3`, `surface_m2`, `absorption`, `rt60_s` and
  `rt60_sabine_s` (per band: `"250"`, `"1000"`, `"4000"` Hz), `damping`, `mean_free_path_m`,
  `echo_density_per_s`, `dominant_material`, `planes` (reflectors), `reverb` (the derived mix:
  `weight` = enclosure, `send_db`, `feedback`, `damping`, `stereo_width`).
- `room_ir`: the room impulse response is registered and in use (tiers that convolve).
- `occlusion`: per emitter `entity`, `band_db` (per band, ≤ 0), `gain_db`, `cutoff_hz`,
  `fraction_blocked`, `detour_m` (shortest edge path minus the direct path), `edges`. While
  `fraction_blocked` is above 0 this loss replaces the physics provider's obstacle amount for the
  emitter; a clear fan (0) leaves the obstacle amount in charge, so solids the analytic scene lacks
  still occlude. An edge adds energy to a blocked fan ray only when the edge → that ray's target leg
  is clear; that leg is cast again once the target or the edge has moved 0.1 m from where it was
  last checked, so a sample sliding behind a second solid while the listener walks drops its edge
  path (ADR-12331).
- `extended`: per line/area source `entity`, `nearest`, `distance`, `along_m`, `inside`, `spread`
  (0 point .. 1 all around), `gain_db`, `variation_db`, `pitch`, `segments_tested`, `taps`.

## `audio.acoustics_set`

Changes the tier (which resets the budget), switches and budgets, and can install an analytic
scene. Inserts the resource if it is missing.

```json
{ "method": "audio.acoustics_set",
  "params": { "tier": "deck",
              "primitives": [ { "kind": "ground", "material": "earth" },
                              { "kind": "sphere", "center": [0, 1, 2.5], "radius": 1.5, "material": "rock" },
                              { "kind": "cave", "center": [8, 2, 22], "half_extents": [3, 2, 8],
                                "wall": 3, "open": "-z", "material": "wet_rock" } ] } }
```

Parameters: `tier`, `enabled`, `occlusion`, `room`, `room_ir`, `extended` (booleans),
`queries_per_frame` (0..=100000), `room_rays_per_frame` (0..=4096), `primitives` (up to 512; an empty
list removes the geometry). Primitive kinds: `ground` (`height`), `sphere` (`center`, `radius`), `box`
(`center`, `half_extents`), `cave` (`center`, `half_extents`, `wall`, `open`: `-x`, `+x`, `-z`, `+z`)
and `tunnel` (`axis`: `x` or `z`). Materials: `rock`, `wet_rock`, `sand`, `ice`, `wood`, `foliage`,
`concrete`, `metal`, `glass`, `water`, `snow`, `earth`. Result: `created`, `tier`, `enabled`,
`geometry`, `primitives` (count installed), `budget`.

## `audio.acoustics_probe`

What a listener hears of a source, settled (every amortised fan ray and edge search done at
once), over the installed geometry or inline `primitives`. Give `emitter` (a point), `line` (with
`closed`) or `area`. `max_distance` is the emitter's range in meters (0.001..=100000, default
200).

```json
{ "method": "audio.acoustics_probe",
  "params": { "listener": [0, 1.7, 5], "line": [[-30, 0.2, 0], [30, 0.2, 0]],
              "primitives": [ { "kind": "sphere", "center": [0, 1, 2.5], "radius": 1.5 } ] } }
```

Result: `listener`, `source` (the nearest point for a line or area), `distance`, `tier`,
`geometry`, `extended` (as in `audio.acoustics_info`), and with geometry `occlusion`,
`occlusion_queries`, `room` and `early_reflections` (`delay_ms`, `gain_db` per band, `direction`,
`material`).

## `audio.set_extended_source`

Makes an emitter a line or area source, or a point again.

```json
{ "method": "audio.set_extended_source",
  "params": { "entity": 4294967310, "line": [[-30, 0.2, 0], [0, 0.2, 1], [30, 0.2, 0]] } }
```

Parameters: `entity` (must have an `AudioEmitter`), `line` (up to 4096 points, `closed`) or `area`
(up to 1024 points), `reference_m` (0.01..=1000, default 2), `variation_db` (0..=24, default 3),
`variation_cell_m` (0.1..=1000, default 8), `seed`, `remove`. Points are world space. Result:
`entity`, `length_m`, `removed`.

## Errors

- `F0013`: no audio in this app (`UNSUPPORTED`).
- `F0003`: the entity does not exist (`NOT_FOUND`).
- `INVALID_PARAMS`: an unknown tier, material, primitive kind or open face; a number out of range;
  a line with fewer than two points or an area with fewer than three; an entity without an emitter.

## Checking a scene

1. `audio.acoustics_set { "tier": "desktop", "primitives": [...] }`.
2. `audio.acoustics_probe` with the listener in the open, behind the boulder and deep in the cave.
   For a point `emitter` behind the boulder, `occlusion.band_db["4000"]` is far below `band_db["250"]`
   and `edges` ≥ 2; for the creek as a `line`, `fraction_blocked` is the share of the creek the
   boulder hides (the line is sampled at equal-energy points along itself) and `gain_db` stays above
   about −10 dB. Deep in the cave `room.enclosure` is near 1 and `room.rt60_s["1000"]` is longer than
   at the mouth.
3. In a running game, `audio.acoustics_info` after a few frames: `frame.occlusion_queries` stays at
   or under `budget.queries_per_frame`.
