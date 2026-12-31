# Terrain display displacement

The drawn terrain can move with up to four directional sine waves: a slow swell on a mud flat,
a heat shimmer on dunes, a ground quake. The waves live only in the display. Physics,
simulation, navigation and every exact height query keep reading the heightfield. ADR-16086
records the design.

The waves are a sum of sines, evaluated in the terrain vertex shader:

```text
offset(x, z, t) = Σ a_i · sin(2π · (dir_i · (x, z) / λ_i + p_i − v_i · t / λ_i))
```

`dir_i` is the unit direction the wave travels toward, `λ_i` its wavelength, `a_i` its amplitude,
`v_i` its speed and `p_i` its phase. The vertex moves straight up by the offset. The shading
normal tilts by the sum's analytic derivative. The same offset moves the depth prepass, every
shadow cascade and the velocity pass, which reprojects with the previous frame's phases. A
shadow or a motion vector therefore follows the drawn surface, with no swimming.

**Bounds.** Each wavelength is 0.25 m to 100 km and each speed at most 1000 m/s. The amplitudes
add up to at most 8 m. The slopes `2π·a/λ` add up to at most 1.5, which keeps the surface a
height field that never folds over. A set that breaks a bound is refused whole.

**LOD.** A wave fades out on a band whose vertices are too far apart to draw it. Its weight is 1
at four vertices per wavelength or more and 0 at two or fewer, linear between. The weight depends
only on the vertex's pyramid level, so two nodes that share a vertex move it the same way, and
no crack opens between LOD bands.

**CPU mirror.** `DisplayDisplacement::offset` evaluates the same sum in `f64` with
`regia_core::math::det` sines (the same bits on every target), so a lockstep game may read it.
`regia_terrain::displayed_height` adds it to the exact bilinear height. The GPU's `f32` result
stays within `DisplayDisplacement::gpu_tolerance_m` of the mirror: a bound of 1.8 mm for the four-wave
set of the test over ±4 km, with 0.11 mm seen on lavapipe (`crates/regia_terrain/tests/display_displacement_gpu.rs`).

**Clock.** The host owns the display clock (`TerrainDisplayDisplacement::set_time`, or `time_s`
below). The engine never advances it, so a replay or a lockstep game shows the same waves on
every machine. It is in seconds.

**Picking.** `pick_terrain` (and so `terrain.raycast` and the editor's terrain pickers) hits the displayed surface while the resource is
in the world and any wave is on. `raycast_displayed` does the same for host code.
`raycast_with_holes`, `TerrainMap::sample_bilinear` and the physics collider stay exact.

## Setup

The draw owns the waves. Insert its handle as a resource so that the agent methods, picking and
game code reach it:

<!-- ignore-reason: `draw` is the game's `TerrainSharedDraw` and `world` its own `World` -->
```rust,ignore
let handle = draw.display_displacement_handle();
world.insert_resource(handle.clone());
handle.set(DisplayDisplacement {
    waves: [
        DisplayWave { amplitude_m: 0.3, wavelength_m: 24.0, direction_deg: 45.0, speed_m_s: 2.0, phase_turns: 0.0 },
        DisplayWave::default(), DisplayWave::default(), DisplayWave::default(),
    ],
})?;
handle.set_time(seconds_since_level_start);
```

## Methods

- `terrain.display_displacement {}` reads the waves.
  - `active`: whether any wave is on (amplitude above 0).
  - `waves`: four objects, one per wave slot (fields below; amplitude 0 = off).
  - `time_s`: the display clock.
  - `total_amplitude_m`, `total_slope`: the sums the bounds limit.
  - `max_amplitude_m` (8), `max_slope` (1.5), `max_waves` (4): the bounds.
- `terrain.set_display_displacement { waves?, time_s? }` replaces the waves and/or sets the clock.
  - `waves`: up to four objects. Any field left out takes its default; slots left out are off;
    `[]` turns the displacement off.
  - The set is validated as a whole. On a refusal nothing changes.
  - The draw applies the change on its next frame. Returns `before` and `after` in the form
    of `terrain.display_displacement`.
- `terrain.displayed_height { at, time_s? }` probes up to 64 points `[[x, z], ...]` (meters) on
  the first terrain, at `time_s` (default: the display clock). Each `probes` entry holds:
  - `exact_height`: the bilinear heightfield, the height physics uses.
  - `offset`: the displacement at full detail.
  - `displayed_height`: `exact_height + offset`.
  - `displayed_normal`: the terrain normal tilted by the waves' gradient, as the color pass
    shades it.
  - Also `entity` (the terrain read), `active` and `time_s`. With no resource in the world the
    offset is 0.

| Wave field | Meaning | Default |
|---|---|---|
| `amplitude_m` | Height of a crest above the mean, meters. 0 = off | 0 |
| `wavelength_m` | Crest-to-crest distance, meters (0.25 to 100 000) | 16 |
| `direction_deg` | Compass direction the wave travels toward: 0 = +Z, 90 = +X | 0 |
| `speed_m_s` | How fast crests travel, meters per second (−1000 to 1000) | 0 |
| `phase_turns` | Phase at time 0, in turns (1 = a full wavelength) | 0 |

### Examples

Read the waves:

```json
{"method":"terrain.display_displacement","params":{}}
```

Set one slow swell and the clock:

```json
{"method":"terrain.set_display_displacement","params":{"waves":[{"amplitude_m":0.3,"wavelength_m":24.0,"direction_deg":45.0,"speed_m_s":2.0}],"time_s":12.5}}
```

Probe two points at a given time:

```json
{"method":"terrain.displayed_height","params":{"at":[[0.0,0.0],[12.0,-8.0]],"time_s":12.5}}
```

## Errors

Refusals that come from the waves or the probe points name their cause in `data.reason`.

- `F0003`:
  - no `TerrainDisplayDisplacement` resource in the app (`terrain.display_displacement`,
    `terrain.set_display_displacement`; no `data.reason`);
  - `no_terrain`: the world has no `Terrain` (`terrain.displayed_height`).
- `F0002`:
  - `not_finite`: a field, `time_s` or a point that is not a finite number;
  - `negative_amplitude`: an amplitude below 0;
  - `wavelength_out_of_range`: a wavelength outside 0.25 m to 100 km;
  - `speed_out_of_range`: a speed above 1000 m/s in size;
  - `amplitude_sum`: the amplitudes add up to more than 8 m;
  - `slope_sum`: the slopes `2π·a/λ` add up to more than 1.5;
  - `too_many_waves`: more than four waves;
  - `bad_wave`: a wave that is not an object, has an unknown field, or a field of the wrong type;
  - more than 64 points, or `waves` and `time_s` both missing (no `data.reason`).

## Known limits

- Grass, scatter and impostors do not ride the waves. They stay on the exact surface, so tall
  waves under grass show it floating or buried.
- Mesh-layer mouth bands are drawn displaced, but the CPU pick tests them against the exact
  surface.
- `TerrainSharedDraw::displayed_heights` applies every wave at full weight. On a far LOD band
  that has faded a short wave, it can differ from the drawn surface by that wave's amplitude.
- While a wave moves, the cached shadow cascades redraw every frame: their cache key includes
  the wave rows.
- The waves do not move the terrain's water plane.
