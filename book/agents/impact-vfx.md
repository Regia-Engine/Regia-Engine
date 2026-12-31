# High-speed and impact VFX

Engine capabilities for high-speed velocity-inheriting trails, very bright distant flashes,
emitter-attached heat haze, expanding shock-front rings with radial distortion edges, coordinated
impact effect sets, and long-running aftermath fire and smoke (`regia_vfx::impact_fx`, ADR-15935).

## Capabilities

- **High-speed velocity-inheriting emitters with sub-frame spawning** (`AttachedEmitter`,
  `VfxInstance::set_subframe_spawning`, `high_speed_trail_def`): emitters moving at 120–150+ m/s
  interpolate spawn positions across the frame motion segment using the exact pre-step rate or
  distance accumulator and pre-integrate each sub-frame particle under implicit Euler gravity,
  wind, and drag. Trails remain continuous with no frame-step gaps at both 30 and 60 fps.
- **Emitter-attached heat haze** (`AttachedHeatHaze`, `attached_heat_haze_def`): screen-space
  refraction cards follow an entity's motion with sub-frame placement and velocity inheritance,
  cutting off cleanly past `max_distance_m` to skip the scene-copy pass at distance.
- **Very bright far flash with bloom and exposure response** (`FarFlashSpec`, `FarFlashes`,
  `FarFlashExposure`): flashes kilometres away (even past `camera.far`) range-fit inside
  `0.85 * camera.far` while preserving angular size, clamp pre-exposed HDR emission below
  `Rgba16Float` overflow so the core never turns black, excite the 5-mip dual-filter bloom halo
  and GPU luminance histogram, and drive a fast-attack / slow-recovery camera stop-down curve.
- **Shock-front ring and impact effect set** (`ShockFrontRingSpec`, `ShockFrontRings`,
  `DistortionMode::ShockRing`, `ImpactEffectSetSpec`, `spawn_impact_effect_set`): expands radially
  at a configurable `speed_mps` (`r(t) = initial_radius_m + speed_mps * t`), emitting dust and
  condensation ring particles along the perimeter together with a screen-space radial distortion
  edge. `ImpactEffectSetSpec` coordinates the shock ring, ballistic ejecta, budgeted mesh debris
  (`DebrisBursts`), optional impact flash, and optional persistent aftermath fire.
- **Long-running persistent fire and smoke** (`PersistentFireSiteSpec`, `PersistentFireSites`,
  `FIRE_LIGHT_PERSISTENT`): open-ended (`duration: None`) fire, smoke, embers, heat haze, and
  indefinite flickering point lights bounded by `particle_budget` and `light_budget`, with
  four distance LOD bands (`near`, `mid`, `far`, `culled`) and flat container/memory usage over
  hours of continuous runtime.

## Agent methods

| Method | Tool | Kind | Purpose |
|---|---|---|---|
| `vfx.far_flash` | `vfx_far_flash` | play | Trigger a range-fitted bright far flash with bloom and exposure response. |
| `vfx.attached_trail` | `vfx_attached_trail` | play | Spawn an entity with a high-speed velocity-inheriting trail and optional attached heat haze. |
| `vfx.shock_ring` | `vfx_shock_ring` | play | Spawn an expanding shock-front ring at a set speed with dust/condensation and a radial distortion edge. |
| `vfx.impact_set` | `vfx_impact_set` | play | Spawn a coordinated impact set (shock ring, ejecta, budgeted debris, optional flash and persistent fire). |
| `vfx.persistent_fire` | `vfx_persistent_fire` | play | Spawn a long-running distance-LOD crash-site fire and smoke system within particle and light budgets. |
| `vfx.impact_state` | `vfx_impact_state` | read | Inspect active far flashes, exposure stop-down EV, shock rings, attached emitters, persistent fire LOD/counts, and scene container sizes. |

## Parameters

### `vfx.far_flash`

- `position` (required `[x, y, z]`): world-space flash position (may lie past `camera.far`).
- `physical_radius_m`: physical core radius in metres (`0.25..=50000`).
- `peak_radiance`: peak linear HDR core radiance (`1..=12000`).
- `angular_veil_deg`: angular radius of the atmospheric forward-scatter veil in degrees (`1..=68`).
- `veil_strength`: ratio of atmospheric veil radiance to core radiance (`0..=0.25`).
- `rise_s`, `hold_s`, `decay_s`: flash brightness envelope rise, hold, and decay durations in seconds.
- `color`: `[r, g, b]` linear chromaticity.
- `max_stop_down_ev`: maximum camera glare stop-down in EV (`0..=8`).
- `attack_s`, `release_s`: asymmetric exposure stop-down attack and recovery time constants in seconds.
- `seed`: deterministic 64-bit integer seed.

### `vfx.attached_trail`

- `position` (required `[x, y, z]`): initial world position of the spawned emitter entity.
- `velocity`: optional `[vx, vy, vz]` world velocity override in m/s (`<= 10000`).
- `effect`: optional name of an existing system in `VfxLibrary`; omitted builds a high-speed burning trail.
- `subframe_spawning`: enable sub-frame spawn interpolation along the frame motion segment (default `true`).
- `scale`: spatial scale multiplier (`0.05..=20`).
- `intensity`: emission intensity multiplier (`0..=4`).
- `smoke_spacing_m`: distance spacing between smoke wake puffs in metres (`0.05..=10`).
- `fire_rate_hz`: emission rate of the incandescent fire core in particles/s (`1..=2000`).
- `fire_velocity_inherit`, `smoke_velocity_inherit`: fraction of host velocity inherited by fire/smoke (`0..=1`).
- `budget`: live particle budget (`64..=32768`).
- `heat_haze`: attach a companion screen-space heat-haze distortion instance (default `true`).
- `haze_strength_px`: heat-haze refraction amplitude in pixels (`0.5..=64`).
- `haze_max_distance_m`: distance cut-off in metres for the companion heat haze (`1..=5000`).
- `max_distance_m`: optional distance cut-off in metres for the main attached emitter (`1..=50000`).
- `seed`: deterministic 64-bit integer seed.

### `vfx.shock_ring`

- `center` (required `[x, y, z]`): world-space ring origin.
- `normal`: `[x, y, z]` plane normal around which the ring expands (default `[0, 1, 0]`).
- `initial_radius_m`: starting radius in metres (`0..=10000`).
- `speed_mps`: radial expansion speed in m/s (`0.1..=10000`).
- `charge_kg`: effective TNT charge (`0.001..=10000000`, 1.8 times a surface burst). Without `speed_mps` the ring follows
  that blast's front, which slows to sound (ADR-17526).
- `max_radius_m`: maximum expansion radius in metres (`> initial_radius_m`, up to `50000`).
- `ring_thickness_m`: dust, condensation, and distortion rim thickness in metres (`0.25..=200`).
- `distortion_px`: peak screen-space radial distortion offset in pixels (`0..=96`).
- `condensation`: condensation mist rim intensity (`0..=1`).
- `dust`: ground dust ring intensity (`0..=1`).
- `ring_segments`: perimeter segment count around the ring (`8..=64`).
- `seed`: deterministic 64-bit integer seed.

### `vfx.impact_set`

- `center` (required `[x, y, z]`): world-space impact origin.
- `normal`: `[x, y, z]` surface normal at the impact site.
- `shock_ring`: enable the shock-front ring layer (default `true`), tuned with `speed_mps`, `max_radius_m`, and `distortion_px`.
- `ejecta`: enable the ballistic particle ejecta curtain (default `true`), tuned with `ejecta_count`.
- `debris`: enable budgeted mesh debris via `DebrisBursts` (default `true`), tuned with `debris_count` and `debris_budget`.
- `flash`: optionally trigger a bright impact flash (default `false`).
- `persistent_fire`: optionally spawn persistent aftermath fire/smoke (default `false`), tuned with `fire_count` and `fire_budget`.
- `seed`: deterministic 64-bit integer seed.

### `vfx.persistent_fire`

- `center` (required `[x, y, z]`): world-space site center.
- `normal`: `[x, y, z]` ground surface normal.
- `scatter_radius_m`: scatter radius across which fire seats are placed (`0..=500`).
- `fire_count`: number of persistent fire/smoke seats (`1..=16`).
- `scale`: spatial scale multiplier (`0.2..=10`).
- `particle_budget`: strict live particle budget summed across all seats (`fire_count * 16..=16384`).
- `light_budget`: maximum flickering point lights contributed by this site (`0..=fire_count`).
- `heat_haze`: enable near-field heat haze distortion (default `true`).
- `haze_strength_px`: heat-haze refraction amplitude in pixels (`0..=48`).
- `haze_cull_distance_m`: distance beyond which heat haze disables to skip the scene copy (`5..=2000`).
- `light_cull_distance_m`: distance beyond which fire point lights cull out (`5..=4000`).
- `near_m`, `mid_m`, `far_m`, `cull_m`: distance LOD band thresholds in metres.
- `seed`: deterministic 64-bit integer seed.

### `vfx.impact_state`

Takes no parameters (`{}`) and returns `exposure_stop_down_ev`, `exposure_target_ev`, `far_flashes`,
`shock_rings`, `attached_emitters`, `persistent_fires`, and `scene_sizes`.

## Examples

```json
{"method": "vfx.far_flash", "params": {"position": [0.0, 2000.0, -10000.0], "peak_radiance": 3200.0, "max_stop_down_ev": 3.5}}
{"method": "vfx.attached_trail", "params": {"position": [0.0, 60.0, 0.0], "velocity": [150.0, -25.0, 0.0], "subframe_spawning": true, "heat_haze": true}}
{"method": "vfx.shock_ring", "params": {"center": [0.0, 0.0, 0.0], "speed_mps": 343.0, "max_radius_m": 200.0, "distortion_px": 14.0}}
{"method": "vfx.impact_set", "params": {"center": [0.0, 0.0, 0.0], "speed_mps": 343.0, "debris_budget": 32, "persistent_fire": true}}
{"method": "vfx.persistent_fire", "params": {"center": [0.0, 0.0, 0.0], "fire_count": 5, "particle_budget": 480, "light_budget": 4}}
{"method": "vfx.impact_state", "params": {}}
```

## Error codes

Refusals use `F0002` with `data.reason` (or `F0016` when `VfxPlugin` is absent):

| `data.reason` | Meaning |
|---|---|
| `missing_param` | A required parameter (`position` or `center`) is absent or null. |
| `invalid_param` | A parameter has the wrong JSON type or fails a general domain check. |
| `non_finite_value` | A numeric parameter is NaN or infinite. |
| `charge_out_of_range` | `charge_kg` is outside its range. |
| `speed_out_of_range` | `speed_mps` or `velocity` magnitude is outside the allowed range. |
| `radius_out_of_range` | A radius or LOD distance is out of bounds, or `max_radius_m <= initial_radius_m`. |
| `radiance_out_of_range` | `peak_radiance` is outside `1..=12000`. |
| `budget_out_of_range` | A particle, fragment, segment, or fire-seat budget is out of range. |
| `unknown_effect` | `vfx.attached_trail` named an `effect` that is not loaded in `VfxLibrary`. |
| `vfx_not_installed` | `F0016`: the app does not have `regia_vfx::VfxPlugin` installed. |

## Verification

- High-speed 150 m/s gap-free trail at 30/60 fps, far flash bloom + GPU auto-exposure, attached
  heat haze, shock-front ring speed + radial distortion, impact set coordination, and 1-hour
  persistent fire stability + distance LOD:
  `cargo test -p regia_vfx --test high_speed_impact_vfx`
- Agent method dispatch, schema, contract, and error-code coverage:
  `cargo test -p regia_agent_render --lib vfx_impact`
