# World displacement (agents)

One shared field moves the drawn world up and down: a ground quake that rolls out from an
impact, a ring that lifts terrain, the lake on it and the grass on both together. Terrain,
water planes, river ribbons, swell, the FFT ocean, lava and grass all read the same function,
so a wave that crosses a shore keeps the water on the ground. ADR-16462 records the design.

The field is a sum of radial waves, in list order. Each wave is a ring that leaves `center` at
`start_tick`:

```text
age    = (tick − start_tick + fraction) / tick_hz                      seconds
r      = front_start + speed · age                                     crest radius
u      = (|p − center| − r) / half_width
h      = A(age) · (1 − u²)²            for |u| < 1, else 0
A(age) = max_height · ramp, ramp rising 0 → 1 over ramp_up seconds,
         then falling 1 → 0 over ramp_down seconds (both linear)
```

The shading normal tilts by the analytic gradient of the sum. A wave is finished once its down
ramp ends, and a finished wave costs nothing.

**Game tick only.** The field is a function of the game tick and the fraction of the way to the
next tick. It never reads a render clock, so a replay or a lockstep game draws the same field on
every machine. The host calls `WorldDisplacement::set_tick` from its simulation step (or
`world_displacement.set_tick` below). The tick held before a call becomes the previous frame of
the motion vectors.

**CPU mirror.** `WorldField::sample` evaluates the same math in plain `f32` using only `+ − × ÷`,
`sqrt` and comparisons. IEEE 754 rounds each of those exactly, so the result has the same bits on
x86-64 and aarch64. The GPU's result stays within `WorldField::gpu_tolerance_m` of the mirror
(`crates/regia_terrain/tests/world_displacement_gpu.rs`).

**Cap.** At most 32 waves are kept. The host lowers the cap to 16 on the low tier
(`set_wave_cap`, or `cap` below). Past the cap the oldest waves in the list are dropped, and
`status.dropped` counts them. Each `|max_height|` is at most 64 m.

**What moves.**

- Terrain: the color, depth, shadow and velocity passes. Draw bounds grow by the summed height
  of the running waves, and the cached shadow pages redraw while a wave runs.
- Water bodies: planes, ribbons, swell, the FFT ocean and lava. A body's rest level never changes. The
  camera-below-surface test and the shore wet test use the raised surface. While a wave is drawn,
  plane bodies switch to a finer grid (cells at most half the narrowest ring's half width, up to
  128 per side) and go back to their 8 x 8 grid at rest.
- Grass clumps rise and tilt with the ground at the clump's root.
- Floating bodies, when the host wraps its water lookup with
  `regia_terrain::water_body::with_world_displacement`: they see the raised height, the tilted
  normal and the field's rate of rise (`WorldField::vertical_velocity`) added to the surface's
  vertical velocity, so drag carries a floater up a rising crest and down a falling one.

**What does not move.** Physics colliders, `TerrainMap` heights, navigation and AI keep the
exact surface. The field is display only unless the host feeds it to its own code.

## Setup

`TerrainPlugin` inserts the `WorldDisplacement` resource. Water reads it on its own. The
terrain draw needs the same handle:

<!-- ignore-reason: `draw` is the game's `TerrainSharedDraw` and `world` its own `World` -->
```rust,ignore
let field = world.resource::<WorldDisplacement>().clone();
draw.set_world_displacement_handle(field.clone());
field.set_waves(&[DisplacementWave {
    center: [120.0, -40.0],
    start_tick: impact_tick,
    tick_hz: 60.0,
    speed: 25.0,
    front_start: 0.0,
    profile: RadialProfile::Bell { half_width: 6.0 },
    max_height: 1.5,
    ramp_up: 0.25,
    ramp_down: 3.0,
}])?;
// Every simulation step:
field.set_tick(tick, 0.0);
```

## Methods

- `world_displacement.set_waves { waves, cap? }` replaces the waves.
  - `waves`: wave objects (fields below; at most 256 per call). Any field left out takes its
    default. `[]` clears the field.
  - `cap`: the number of waves kept, 1 to 32.
  - The list is validated as a whole. On a refusal nothing changes. Every draw applies it on
    its next frame. Returns `before` and `after` in the form of `world_displacement.status`.
- `world_displacement.set_tick { tick, fraction? }` sets the game tick the field is drawn at.
  `fraction` is the way to the next tick, `[0, 1)`, default 0.
- `world_displacement.status { at? }` reads the field.
  - `status`: `waves` (in the list), `running` (not finished at this tick), `drawn` (sent to the
    GPU), `cap`, `dropped`, `tick`, `fraction` and `height_bound_m` (the sum of the running waves'
    `|max_height|`).
  - `waves`: the list, `max_waves` (32), `max_waves_low_tier` (16), `max_height_m` (64).
  - With `at` (up to 64 points `[[x, z], ...]`, meters), `probes`: per point `height`,
    `gradient` `[dh/dx, dh/dz]` and the up `normal` the field tilts to.

| Wave field | Meaning | Default |
|---|---|---|
| `center` | World `[x, z]` the ring leaves from, meters (`centre` is accepted too) | `[0, 0]` |
| `start_tick` | Game tick the wave starts at | 0 |
| `tick_hz` | Game ticks per second | 60 |
| `speed` | Speed the crest travels outward, m/s (negative closes in) | 10 |
| `front_start` | Crest radius at the start tick, meters | 0 |
| `profile` | `{ "kind": "bell", "half_width": m }`: the bell's half width across the crest | bell, 10 m |
| `max_height` | Peak height after the up ramp, meters (negative digs a trough) | 0 |
| `ramp_up` | Seconds the height rises over | 1 |
| `ramp_down` | Seconds the height falls over after the up ramp | 1 |

### Examples

One ring from an impact at tick 600:

```json
{"method":"world_displacement.set_waves","params":{"waves":[{"center":[0.0,0.0],"start_tick":600,"speed":20.0,"profile":{"kind":"bell","half_width":6.0},"max_height":2.0,"ramp_up":0.5,"ramp_down":3.0}]}}
```

Step the field and probe it:

```json
{"method":"world_displacement.set_tick","params":{"tick":660,"fraction":0.5}}
{"method":"world_displacement.status","params":{"at":[[20.0,0.0],[0.0,0.0]]}}
```

Take `seeing.screenshot` at two ticks to see the ring move.

## Errors

Refusals name their cause in `data.reason`.

- `F0003`:
  - `no_world_displacement`: the app has no `WorldDisplacement` resource (add
    `TerrainPlugin`, or insert one).
- `F0002`:
  - `not_finite`: a wave field or a probe point that is not a finite number;
  - `out_of_range`: a field outside its range (`tick_hz` and `half_width` above 0, `|max_height|`
    at most 64 m, ramps at least 0), or a `cap` outside 1 to 32;
  - `too_many_waves`: more than 256 waves in one call;
  - `bad_wave`: `waves` is not an array, or a wave is not an object, has an unknown field or a
    field of the wrong type;
  - `bad_tick`: `tick` is not an unsigned integer, or `fraction` is outside `[0, 1)`;
  - more than 64 points, or `at` that is not an array (no `data.reason`).

## Known limits

- No LOD fade: a far band whose vertices are farther apart than the bell is wide samples the
  bell coarsely.
- The terrain draws the field at its own vertices, which are no closer than its heightmap
  samples: keep the sample spacing at most about half the narrowest bell's half width. On a
  coarser terrain the ring is faceted in its shading.
- While a wave runs, the sun cascades draw each caster vertex lowered by the field's local
  curvature bound, so their coarser mesh never lies above the drawn surface: a crest's cast
  shadow is slightly shorter (under a tenth of the bell's height at 2 m spacing). Each cascade's
  caster list is culled with boxes grown by `height_bound_m`.
- Grass tilts at the clump root; a crest narrower than a clump bends the whole clump as one.
- Scatter, decals and impostors stay on the exact surface.
- River ribbons and mesh bodies lift at their own vertices: a ring narrower than their vertex
  spacing shows mostly in the shading.
- The terrain's built-in shoreline `WaterPlane` (`TerrainGpu`'s water pass) stays at its level;
  water bodies (`WaterBody`) follow the field.
