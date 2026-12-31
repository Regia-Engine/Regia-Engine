# Wind field (agents)

One deterministic wind field drives plants, grass, cloth, drag on bodies and the effects that want
wind (spec 141 § 5, ADR-11450). It is a pure function of the world seed, the weather state (the mean
wind, the gustiness and the gust fronts in flight), the local sources and the simulation tick.
`regia_scene::wind_field::WindField::sample(position, tick)` is its CPU mirror (`f32`, a fixed
evaluation order, no fused multiply-add); the GPU wind volumes of
`regia_render::foliage_dynamics` hold the same values at their grid points. The foliage passes read
the volumes; gameplay reads the mirror.

The field is opt-in. The host adds `regia_scene::wind_field::WindFieldPlugin` for tick updates,
`SceneWind` synchronization and source gathering. Create the resource by inserting a `WindField`
or calling `wind.set_field`. Automatic updates require the host plugin in either case.
`regia_vfx::weather::WindFieldWeatherPlugin` includes that plugin, draws the weather's gust fronts
and turns crash blast fronts into sources. `regia_framework::physics_wind::ExplosionWindPlugin`
turns explosions into sources.

## Layers

Summed in this order at a point `p` on tick `t`:

| Layer | What it is | Where it comes from |
|---|---|---|
| Mean | The 10 m reference wind on world X and Z. | `SceneWind::mean_m_per_s`, copied every tick (no `SceneWind`: calm). |
| Profile | `ln(z/z₀) / ln(10/z₀)` above a canopy, `u(h) e^(a (z/h − 1))` inside it; zero at or below `z₀`. `z` is the height above `ground_height_m`. | `RoughnessMap` (`z₀` per coarse cell; water 0.0002 m, grass 0.03 m, crops 0.1 m, forest 1 m; default 0.03 m), `canopy_height_m`, `canopy_attenuation` (2.5). |
| Shelter | A speed factor and a wake factor. | `WindShelter` (ADR-11116): the terrain, world-geometry and canopy obstruction table per 16 m cell and 16 wind sectors (a lee at 0.35 of the free stream out to 5 obstacle heights, 0.8 by 15; wake turbulence up to 1.5×; hill speed-up `2 h / L_half` up to 1.6×) and the canopy height and density map at 4 m. Built from `ShelterInputs` by `ShelterInputs::build` (a background job after a terrain or geometry edit), installed with `WindField::set_shelter`; the GPU volume reads the same maps. See [Foliage dynamics: weather](foliage-dynamics.md#weather-shelter-rain-snow-and-storm-breaks). |
| Turbulence | Three octaves (48, 12 and 3 m) of divergence-free curl noise weighted by the Kaimal spectrum at 10 m, carried downwind with the mean, slowly evolving. Standard deviation `σ = I_u × mean speed`. | `turbulence_intensity` (`0.1 + 0.4 × gustiness`, or the pinned `turbulence`); the seed. |
| Gust fronts | Discrete traveling fronts: a smoothstep rise, an exponential decay behind the peak, a Gaussian across. | The weather's seeded Poisson draw (one per 20 s at gustiness 0.15 and 8 m/s, scaled by both), and `wind.gust`. At most 8 in flight. |
| Sources | `WindSource` components (below) and the automatic wakes of moving bodies. | Entities, `wind.add_source`, crash blasts, explosions, moving bodies. |

`SceneWind` mode `Off` makes the field zero everywhere, sources included. A calm `SceneWind`
(a held zero) keeps the sources.

## Sources

| `kind` | Model | Parameters (default, range) |
|---|---|---|
| `blast` | A radial front at `front_speed_m_per_s` (0: the decaying front of `charge_kg`, ADR-17526); behind it a Friedlander pulse (positive, then a weaker reverse) whose peak follows the Kinney–Graham overpressure at the scaled distance `R / W^(1/3)`. Despawned once spent. | `charge_kg` (10, 0.001–1e6), `front_speed_m_per_s` (60, 1–2000), `start_tick` (now) |
| `rotor` | Momentum-theory downwash `v_i = sqrt(T / (2 ρ A))` in the column below the rotor; within one radius of the ground it turns into a radial wall jet that decays with radius. | `thrust_n` (19620, 1–1e7), `radius_m` (5, 0.1–100) |
| `vehicle` | A pushed bow ahead and a following wake behind a moving body; nothing below 1 m/s. | `velocity_m_per_s` ([10, 0, 0], each component within ±200), `frontal_area_m2` (3, 0.01–500) |
| `directional` | A soft-edged cylinder of constant velocity from the source along the velocity (a fan, a vent). | `velocity_m_per_s` ([0, 0, 5]), `length_m` (10, 0.1–1000), `radius_m` (2, 0.1–500), `soft_edge_m` (0.5, 0–100) |
| `swirl` | A Rankine vortex: solid-body inside `core_radius_m`, `1/r` outside, fading at `radius_m` and `half_height_m`. | `axis` ([0, 1, 0]), `core_radius_m` (2, 0.01–500), `max_speed_m_per_s` (10, −200–200), `radius_m` (20, 0.1–1000), `half_height_m` (10, 0.1–1000) |
| `radial` | A push (positive) or pull (negative) with a quadratic falloff. | `strength_m_per_s` (5, −200–200), `radius_m` (5, 0.1–1000) |

The position is the entity's current world translation (composed from local `Transform` components
up its `ChildOf` chain, falling back to `GlobalTransform` when no `Transform` is present);
directions are world space. Each tick the field keeps at most `max_sources` (16 by default, the
tier's limit, at most 64): `gameplay` sources first, then by strength over distance to the focus,
with replay-stable tie-breaks on quantized position, kind and parameters, and exact position (id
only for identical duplicates). The rest are dropped and counted in `dropped_sources` (and
`dropped_sources_last_tick`).

## Automatic wakes

Every dynamic or kinematic rigid body with a non-sensor collider that moves at 1 m/s or more blows a `vehicle`
source of its own, with no component to add (spec 141 § 5.5, ADR-11113): `regia_framework::wind_wakes::WindWakePlugin`
(added by `FoliageContactPlugin`; a dedicated server that runs the field adds it itself) offers them through
`regia_scene::wind_field::WindAutoSources` in `FixedUpdate` before the field's advance, and the field ranks them with
the authored sources under the same `max_sources` limit.

- **Velocity**: the body's `Velocity`, else its motion over the field's ticks (a kinematic body moved by its
  `Transform`).
- **Frontal area**: the silhouette of its collider along that velocity (exact for spheres, capsules, cylinders and
  boxes; hulls and meshes use their bounding box; a compound sums its children), at most 400 m². A body under
  0.03 m² across (a bullet, a pebble) blows none.
- **Skipped**: sensors, static bodies, ragdoll limbs, and a body that carries its own `WindSource` (that source
  replaces the wake).
- **Override**: `WindWake` (reflected, optional): `Off`, or `FrontalArea(m²)`.
- `wind.field` lists them with `auto: true`; their `id` is the body's, and `wind.remove_source` refuses it (`F0003`):
  give the body `WindWake::Off` instead.

The list is built in entity order on the simulation tick from simulation state, so a server and its clients blow the
same wakes.

## Methods

| Method | Params | Result |
|---|---|---|
| `wind.field` | none | `{ tick, tick_hz, off, layers: { mean, profile, shelter, turbulence }, gusts, dropped_gusts, max_gusts, sources: [{ id, position, gameplay, source, auto }], source_entities, max_sources, dropped_sources, dropped_sources_last_tick, settings, at_focus }`; `auto` marks a moving body's wake |
| `wind.sample` | `points` (1 to 4096 `[x, y, z]`), `tick?` (default: the field's tick) | `{ tick, samples: [{ velocity, turbulence, gusting }] }`: the CPU mirror, the same numbers `WindField::sample` gives |
| `wind.set_field` | `turbulence?` (0–1, `null` unpins), `gustiness?` (0–1, `null` unpins), `seed?`, `max_sources?` (1–64), `focus?` (`[x, y, z]`) | `{ before, after, inserted }`; inserts a default field when there is none |
| `wind.gust` | `amplitude` (extra m/s at the peak, 0–200), `direction?` (`[x, z]`, default the mean's, +X when calm), `extent?` (lateral σ, 10–2000, default 200), `speed_m_per_s?` (1–200, default 1.1 × mean, at least 2), `distance_m?` (upwind of the focus, 0–5000, default 50), `rise_m?` (1–200, 15), `decay_m?` (1–1000, 60) | `{ gust, peak_tick_at_focus, gusts_in_flight }` |
| `wind.add_source` | `kind`, `position`, `gameplay?` (false), the kind's parameters | `{ id, position, gameplay, source, source_entities }` |
| `wind.remove_source` | `id` | `{ removed }` |

## Errors

| Code | When |
|---|---|
| `F0002` | A parameter is missing, of the wrong type or out of range; `data.param` names it and `data.expected` says what was wanted. |
| `F0003` | The app has no `WindField` (the hint says what to add; `wind.set_field` inserts one), or `wind.remove_source` names no wind source. |
| `wind_gust_limit` | `wind.gust` while 8 fronts are in flight. |
| `wind_source_limit` | `wind.add_source` when `max_sources` sources already exist. |

## Who reads it

- `WindDrag` bodies (ADR-3348) feel the mirror at their position when a field exists, else the
  scene wind as before.
- Cloth (ADR-2884) receives the mirror at the cloth entity's position, times its `wind_scale`.
- The sea keeps reading `SceneWind`'s mean (`sea_wind_of`), so waves are unchanged.
- The GPU volumes: the near volume is camera-centered, re-centered in whole cells, stored toroidally,
  with two time slices (current and previous) for motion vectors; Desktop High 128 × 32 × 128 cells
  of 2 m, Desktop Low and macOS 64 × 16 × 64 of 4 m, the Deck 64 × 16 × 64 of 4 m every second
  tick, phones 32 × 8 × 32 of 4 m every second tick; the coarse level 128 × 8 × 128 cells of 16 m
  refreshed every 15 ticks.

## Example

```json
{ "method": "wind.set_field", "params": { "seed": 7, "gustiness": 0.4 } }
{ "method": "wind.add_source", "params": { "kind": "rotor", "position": [0, 30, 0], "thrust_n": 19620, "radius_m": 5 } }
{ "method": "wind.sample", "params": { "points": [[0, 20, 0]] } }
```

A new source joins the field on the next simulation tick (the field gathers its sources in
`FixedUpdate`). After that tick the sample's `velocity[1]` is about −10.1 m/s: the momentum-theory
downwash of a 2 t helicopter with a 5 m rotor.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
wind.field
wind.gust {"amplitude": 4.0, "direction": [1.0, 0.0], "extent": 200.0}
wind.remove_source {"id": 4294967310}
```
