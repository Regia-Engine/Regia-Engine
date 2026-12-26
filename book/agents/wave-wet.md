# Moving-water wetness

Wetness that follows moving water and then dries. The film lives in the same `WetnessMask`
the shoreline sand uses. `terrain.wgsl` samples that film when a beach water level is set
and a cover map is installed (ADR-16544). The buffer is render-only: gameplay wetness stays
on the swash mask (`SwashWetnessMask`), and stepping this film does not write the swash sim.

`terrain.wave_wet` reads the film. `terrain.wave_wet_set` installs or clears it.
`terrain.wave_wet_step` advances it. `{}` on the query or the set creates the default dry
beach when none is present: 32 by 16 cells of 0.25 m, origin at `(0, 0)`. `{}` on the step
takes one frame with no water, no rain and no weather wetness.

```json
{"jsonrpc":"2.0","id":1,"method":"terrain.wave_wet","params":{}}
```

```json
{"jsonrpc":"2.0","id":1,"method":"terrain.wave_wet_set","params":{"dry":true}}
```

```json
{"jsonrpc":"2.0","id":1,"method":"terrain.wave_wet_step","params":{"runup":2,"frames":1,"dt":0.05}}
```

```text
terrain.wave_wet { "points": [[1.0, 1.0]] }
terrain.wave_wet_set { "width": 32, "rows": 16, "cell_m": 0.25 }
```

## The film

While water covers a texel, wetness rises toward 1. Coverage is the swash depth, or, on open
water, how far the displaced surface stands above the ground (`open_water_y` minus
`ground_y`), whichever is larger. The rise is a soft fade at the waterline:
`smoothstep(0, 1.4, 1 - exp(-depth / soften_m))` divided by `smoothstep(0, 1.4, 1)`, so deep
water is 1. The default `soften_m` is 0.25 m.

After the water leaves, the film decays. The flat-ground rate is 0.02 per second. A slope
dries faster: the rate is `0.02 * (4 + (1 - 4) * saturate(normal.y) ^ 8)`. A 30-degree slope
has `normal.y = cos(30°)`. Pass `slope_deg` or `normal_y`, not both. Omitting both is flat
ground (`normal.y` 1).

Rain uses the existing precipitation-occlusion value. `occlusion` 1 is open ground and
`occlusion` 0 is a roof. Rain wets only where occlusion is above 0, and only when no water
covers the texel. Any `rain` above 0 opens that branch. The existing weather wetness is
merged with `max(film, weather * occlusion)` into the same buffer, not a second mask.

A gameplay query that needs wetness reads the swash mask. The render film at the same point
can differ: the swash mask is wet at about half a millimetre of depth, while this film is
still in the soft waterline fade there. `render_only` in every result is `true`.

Meshes at the waterline read the same mask by world position and store one float per vertex.
A wet band on a rock base is the ground film faded over 0.25 m of height. One float per
instance cannot hold a wet base and a dry crown. The measured cost is `4 * vertex_count`
bytes and one water test per vertex, against 4 bytes and one test per instance.

## Parameters

`terrain.wave_wet` takes `points`: an array of `[x, z]` world positions, at most 64. Omit it
to skip the point list. The result is
`{ width, rows, cell_m, origin_x, origin_z, mean_wetness, render_only, writer, samples }`.
`samples` is empty when `points` is omitted.

`terrain.wave_wet_set` takes `width`, `rows`, `origin_x`, `origin_z`, `cell_m` and `dry`.
Pass `width` and `rows` together (each 1..=1024, product at most 65536) to resize; that
clears the history. `origin_x`, `origin_z` and `cell_m` (0.01..=100) keep the history.
`dry` true fills the film with zeros. `{}` does not wipe an existing film. The result uses
the same keys as the query, with `samples` empty.

`terrain.wave_wet_step` takes `frames` (1..=4096, default 1), `dt` (0..=60, default 1/60),
`water_depth`, `depths`, `runup`, `slope_deg`, `normal_y`, `rain`, `occlusion`, `weather`,
`soften_m`, `open_water_y` and `ground_y`.

Pass at most one of `water_depth` (metres on every texel), `depths` (one metre value per
texel, row-major, same length as the grid) and `runup` (metres on the seaward half of the
rows). `{}` is no water. `rain`, `occlusion` and `weather` are 0..=1. `occlusion` defaults
to 1 and `rain` and `weather` default to 0. `soften_m` is 0.001..=100 and defaults to 0.25.
Pass `open_water_y` and `ground_y` together (each -1e4..=1e4) or omit both. `frames` times
the texel count must be at most 4000000. The result is
`{ frames, dt, mean_wetness, wet_cells, render_only, writer }`.

## Errors

`wave_wet_bad_params`: a number is non-finite or outside the range above, `width` and `rows`
were not passed together, two of `water_depth`, `depths` and `runup` were passed together,
`slope_deg` and `normal_y` were both passed, `open_water_y` and `ground_y` were not passed
together, or `frames` times the texel count exceeds 4000000.

`wave_wet_size`: the grid is empty or oversized, `width * rows` exceeds 65536, `depths` does
not match the grid, or `points` has more than 64 positions.

`terrain.wave_wet` has no method-specific error. A value outside a dispatcher range, a wrong
JSON type, or an unknown parameter is `F0002`.
