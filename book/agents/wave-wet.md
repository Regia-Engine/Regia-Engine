# Moving-water wetness

Wetness that follows moving water and then dries. The film lives in the same `WetnessMask`
the shoreline sand uses. `terrain.wgsl` samples that film when a beach water level is set
and a cover map is installed (ADR-16544). Stepping this film does not write the swash sim.

There are two ways to run it. In a game with a terrain, a camera and an enabled shore strip, the
engine steps the film by itself every frame ([The live film](#the-live-film)). Without a strip, or
with `driver` set to `manual`, the film moves only when a call steps it.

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

## The live film

While the shore strip runs, the film follows the waves with no call (ADR-16959). It covers a window
of 256 by 256 cells of 0.25 m, 64 m on a side, around the camera. The window moves in whole cells,
so wet ground keeps its value while the camera moves. Ground that enters the window starts dry, and
the last 4 m before its edge fade to dry. After a teleport the new window starts dry.

`driver.state` in the `terrain.wave_wet` result says who steps the film:

| State | Meaning |
|---|---|
| `live` | The engine steps the film. `samples` read the live film and `driver.window` describes it. |
| `manual` | Calls step the film. Also the answer while there is no shore strip, terrain or camera. |
| `off` | The driver is switched off and the terrain draws no live film. |

```json
{"jsonrpc":"2.0","id":2,"method":"terrain.wave_wet","params":{"points":[[0,-4],[0,6]]}}
```

`driver` is `{ mode, state, window, rates }`. `mode` is the setting (`auto`, `manual` or `off`).
`window` is null unless the state is `live`, and otherwise
`{ origin_x, origin_z, cells, cell_m, wet, steps, step_us }`: the corner of the window in terrain
metres, its size, whether any cell is wet, the frames stepped, and the CPU time of the last step in
microseconds.

`terrain.wave_wet_step` is refused with `wave_wet_live` while the state is `live` or `off`. Take the
film over first:

```json
{"jsonrpc":"2.0","id":3,"method":"terrain.wave_wet_set","params":{"driver":"manual"}}
```

Where the film meets rain or other weather wetness, the larger of the two counts. Ground outside the
film looks as it does without it.

### Drying per material

Each ground material dries at its own speed. The material comes from the name of the terrain layer
with the most weight at that point: `sand` (sand and gravel), `rock` (rock, stone, cliff), `soil`
(soil, mud, grass, clay) or `other`.

| Key | Range | Default | Meaning |
|---|---|---|---|
| `evaporation_per_s` | 0..=10 | 0.02 | Share of the film lost to the air per second on flat ground |
| `drainage_per_s` | 0..=10 | 0 | Share that soaks into the ground per second on flat ground |
| `runoff` | 0..=64 | 4 | How many times faster a vertical face dries than flat ground |

The defaults are the same for every material, so a scene looks as before until the rates are set.
This call makes sand drain fast, rock shed its film on slopes, and soil stay wet:

```json
{"jsonrpc":"2.0","id":4,"method":"terrain.wave_wet_set","params":{"rates":{"sand":{"evaporation_per_s":0.01,"drainage_per_s":0.04,"runoff":2},"rock":{"evaporation_per_s":0.03,"runoff":6},"soil":{"evaporation_per_s":0.006,"drainage_per_s":0.002,"runoff":1.5}}}}
```

`WetMaterialTable::with_material_presets()` holds the same numbers for Rust code. The rates apply to
the live film. `terrain.wave_wet_step` uses the shared default. They are not saved with the terrain.

### Gameplay

Rust code asks `WaveWetLive::sample(x, z)` for the wetness at a point in terrain space, for
footprints or friction. It is the value the terrain shader draws and never waits for the GPU.
`WaveWetLive::slump_moisture` turns the film into a moisture mask for the sand slump
([Terrain sand](terrain-sand.md)). Do not use either in a lockstep simulation: the window follows
the local camera, and the steps follow the frame time.

The first frame with a live film compiles the terrain's full ground shader, which can cost a hitch.
Start the shore strip behind a loading screen when that matters.

## The film

While water covers a texel, wetness rises toward 1. Coverage is the swash depth, or, on open
water, how far the displaced surface stands above the ground (`open_water_y` minus
`ground_y`), whichever is larger. The rise is a soft fade at the waterline:
`smoothstep(0, 1.4, 1 - exp(-depth / soften_m))` divided by `smoothstep(0, 1.4, 1)`, so deep
water is 1. The default `soften_m` is 0.25 m. The live film uses 0.01 m, so the thin sheet a wave
leaves on the beach already wets the sand.

After the water leaves, the film decays. The flat-ground rate is 0.02 per second. A slope
dries faster: the rate is `0.02 * (4 + (1 - 4) * saturate(normal.y) ^ 8)`. A 30-degree slope
has `normal.y = cos(30°)`. Pass `slope_deg` or `normal_y`, not both. Omitting both is flat
ground (`normal.y` 1). This decay does not read the mask's `tau_s`: that constant belongs to
`terrain.sand_wet_step` ([Wet sand](sand-wet.md)), which writes the same film and replaces it
when it is called later. Drive one mask with one of the two steps
([Beach contracts](beach-contracts.md#wet-sand)).

Rain uses the existing precipitation-occlusion value. `occlusion` 1 is open ground and
`occlusion` 0 is a roof. Rain wets only where occlusion is above 0, and only when no water
covers the texel. Any `rain` above 0 opens that branch. The existing weather wetness is
merged with `max(film, weather * occlusion)` into the same buffer, not a second mask.

The film a call steps is render-only, and `render_only` in every result is `true`: gameplay reads
the live film ([Gameplay](#gameplay)) or the swash mask (`SwashWetnessMask`). The two can differ at
the waterline: the swash mask is wet at about half a millimetre of depth, while the film is still in
its soft fade there.

Meshes at the waterline read the same mask by world position and store one float per vertex.
A wet band on a rock base is the ground film faded over 0.25 m of height. One float per
instance cannot hold a wet base and a dry crown. The measured cost is `4 * vertex_count`
bytes and one water test per vertex, against 4 bytes and one test per instance.

## Parameters

`terrain.wave_wet` takes `points`: an array of `[x, z]` world positions, at most 64. Omit it
to skip the point list. The result is
`{ width, rows, cell_m, origin_x, origin_z, mean_wetness, render_only, writer, samples, driver }`.
`samples` is empty when `points` is omitted. `width` to `writer` describe the film that calls step,
also while the live film runs.

`terrain.wave_wet_set` takes `width`, `rows`, `origin_x`, `origin_z`, `cell_m`, `dry`,
`driver` and `rates`. `driver` is `auto`, `manual` or `off`. `rates` holds any of `sand`, `rock`,
`soil` and `other`, each with any of the three rate keys; keys left out keep their value, and one bad
entry leaves the whole table unchanged. Both need a running world with water.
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
together, `frames` times the texel count exceeds 4000000, `driver` is not one of its three names, or
`rates` has an unknown material or key, a value out of range, or no water to apply to.

`wave_wet_size`: the grid is empty or oversized, `width * rows` exceeds 65536, `depths` does
not match the grid, or `points` has more than 64 positions.

`wave_wet_live`: `terrain.wave_wet_step` was called while the engine steps the film, or while the
driver is off. Set `driver` to `manual` first.

`terrain.wave_wet` has no method-specific error. A value outside a dispatcher range, a wrong
JSON type, or an unknown parameter is `F0002`.
