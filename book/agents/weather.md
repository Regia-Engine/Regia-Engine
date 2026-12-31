# Weather

The `Weather` resource (`regia_vfx::weather`, ADR-429) drives the [volumetric cloud
layer](clouds.md): coverage, cloud type, density and wind, plus a precipitation value for games to
read. `VfxPlugin` installs the driver (`WeatherPlugin`); nothing happens until a `Weather` resource
exists. Each frame the driver steps it by the game's `Time` (so it pauses and scales with the game)
and writes the result into the `CloudSettings` resource. Coverage, type, density, wind, the
clock and the drift are always written. The genus presets `fair_cumulus`, `cumulus`,
`stratocumulus` and `cirrus` also write altitudes, `shape_scale_m`, `detail_scale_m` and look.
The other presets leave those fields alone. `shadow_map`, `fog_coupling` and `overcast_ibl`
stay as they are.

- **Presets**: `clear`, `fair`, `cloudy`, `overcast` (a low grey stratus deck) and `storm`
  (towering, dense cells in a strong wind), `rain`, `snow` and `blizzard`, and the genus presets
  `fair_cumulus`, `cumulus`, `stratocumulus` and `cirrus` (those four also rewrite the layer
  heights, noise tiles and look).
  `WeatherState::preset(name)`.
- **Transitions** ease with a smoothstep over a given number of seconds of game time. While one
  runs, coverage and cloud type are written in steps of 1/256 and density in 1/64-octave steps, so
  the CPU re-thresholds the weather map at most once per step (a cached noise field, written into
  the same texture: no texture or bind group is created). At rest the values are exact.
- **Wind** drift is integrated over the weather clock and handed to the renderer as
  `CloudSettings::drift_offset_m`: a wind change carries the clouds on from where they are and keeps
  the cloud history valid. (Setting `wind_m_per_s` on `CloudSettings` directly still moves the
  clouds by `wind × time_s`, so a change there jumps them.)
- **Weather cuts**: a change of more than 0.05 coverage, 0.1 cloud type or a 1.25× density ratio in
  one frame (for example `set_now` to another preset, or a `transition_s` of 0) is a cut. That frame
  marches the clouds and the cloud shadow map whole, like a camera cut. Smaller changes are followed
  by the reprojection: the history is clamped toward the fresh samples in proportion to how far
  the weather moved since it was marched, so a transition does not trail its old sky.
- **Precipitation** (`0..1`), with the temperature and the kind, gives what falls: `rain`, `snow` and
  `blizzard` are presets too. With the project's effects on it draws rain and snow, wets surfaces and
  moves the wind near the ground: see [Rain, snow and wet surfaces](weather-precipitation.md). With
  them off (the default) it stays a value to read, `Weather::rates(&config)` or
  `Weather::current().precipitation`.

```rust
use regia::prelude::*;
use regia_vfx::{Weather, WeatherState};

fn start_storm(mut weather: ResMut<Weather>) {
    // Two minutes from whatever the sky shows now to a storm.
    weather.transition_to(WeatherState::STORM, 120.0);
}

fn configure(app: &mut App) {
    app.insert_resource(Weather::new(WeatherState::FAIR));
}
```

### Presets added at run time

A game can add its own named weather while it runs, beside the built-in presets and the ones in
`config/weather.ron` (ADR-14509). `WeatherConfig::insert_preset` checks the definition the same way
a file's presets are checked, then adds it, or replaces the preset with the same name and returns
the old definition:

```rust
use regia::prelude::*;
use regia_vfx::weather::WeatherPresetDef;
use regia_vfx::{Weather, WeatherConfig, WeatherConfigError};

fn add_squall(
    mut config: ResMut<WeatherConfig>,
    mut weather: ResMut<Weather>,
) -> Result<(), WeatherConfigError> {
    config.insert_preset(WeatherPresetDef {
        name: "squall".into(),
        base: "storm".into(),
        gustiness: Some(0.9),
        temperature_c: Some(4.0),
        ..WeatherPresetDef::default()
    })?;
    if let Some(squall) = config.preset("squall") {
        weather.transition_to(squall, 30.0);
    }
    Ok(())
}
```

`render.set_weather { "preset": "squall" }` then finds it too. These definitions are an error, and
the config stays as it was:

- an empty name, or the name of a built-in preset;
- a `base` that is neither a built-in preset nor a preset before this one (a new preset goes after
  every other one, and a replaced preset keeps its place);
- an override value that is NaN or infinite.

Values outside a field's range are clamped, as they are for a file's presets.

## Agent methods

- `render.get_weather` → `{ active, current: { coverage, cloud_type, density, wind_m_per_s,
  precipitation, genus, temperature_c, precipitation_kind, gustiness }, target, transitioning,
  progress, remaining_s, clock_s, drift_m, paused, cloud_layer: { coverage, cloud_type, density,
  wind_m_per_s, drift_m }, presets, rates: { snow_fraction, rain_mm_per_h, snow_we_mm_per_h,
  snow_depth_mm_per_h, drop_lambda_per_mm, visibility_m }, config: { path, format_version, error } }`.
  `visibility_m` is null when nothing falls. Without a
  `Weather` resource `active` is false and `current` is the weather the cloud layer shows (the
  transition fields are absent).
- `render.set_weather { preset?, coverage?, cloud_type?, density?, wind_m_per_s?: [x, z],
  precipitation?, temperature_c?, precipitation_kind?, gustiness?, transition_s?, paused? }` →
  `{ before, after }`. Builds the target from `preset` (a built-in one or one of the project's;
  else the current target) with the given fields replaced and eases to it over `transition_s`
  seconds of game time (0 or absent: at once, a weather cut). With no `Weather` resource it creates
  one from the current cloud layer first, so a call that changes nothing moves nothing. The cloud
  layer is written straight away (`render.get_clouds` shows it before the next frame). `paused`
  stops or resumes the clock, the transition and the wind drift.
- Errors: an unknown preset, a wrong type (a string for a number, `wind_m_per_s` that is not two
  finite numbers, a non-boolean `paused`) or a negative `transition_s` answers `F0002` (invalid
  parameters) and changes nothing.

```json
{ "method": "render.set_weather", "params": { "preset": "overcast", "transition_s": 30 } }
{ "method": "render.get_weather" }
```

To watch a transition, step frames (`playtest` frame stepping or `wait_until`) and poll
`render.get_weather` until `transitioning` is false; a screenshot per step shows the sky change.

## Cost

Per frame, a held camera marches one low-resolution texel in sixteen and one sixteenth of the cloud
shadow map whatever the weather does; `regia_render::cloud_steady_work` gives the count and
`CLOUD_FRAME_SAMPLE_BUDGET` (about 4 M density samples, Desktop High at 1440p with the map on) is
the budget it is tested against. `cloud_work_counters()` counts what the renderer actually did
(view frames marched whole or reprojected, texels marched, map texels, weather map packs, uploads,
textures and weather cuts).

## Checks

- Unit (`regia_vfx::weather`): presets in range; a transition eases monotonically to the exact
  target; turning the wind at t = 1000 s moves the drift by at most `wind × dt` a frame and equals
  the integrated drift; a 10 s clear-to-overcast transition has no weather-cut frame and changes the
  weather map at most once per 1/256 step; `set_now` is a cut and keeps the layer's switches;
  paused weather holds; taking over a layer moves nothing; in an app the plugin follows game time.
- Unit (`regia_render::clouds`): the wind row is unchanged without a drift offset; the CPU weather
  sample follows the integrated drift; the cached weather field gives byte-identical maps;
  weather cuts against transition steps; the weather motion is 0 when still and 1 at a cut; the
  Desktop High 1440p frame fits the sample budget and the full march does not.
- Agent (`regia_agent::weather`): get without weather, set a preset at once, a transition with
  overrides and partial follow-up sets, every bad parameter answers F0002.
- Frames (`regia_vfx/tests/cloud_weather.rs`, GPU): `wind_change_keeps_the_clouds_in_place`
  (no history reset, no displacement, a small error against the full march),
  `weather_cut_marches_the_whole_frame` (SSIM ≥ 0.95 against a fresh full march),
  `coverage_transition_tracks_the_full_march` (half way and after settling),
  `weather_transition_stays_inside_the_work_budget` (counted: exactly the steady-state texels a
  frame, no whole-map march, no texture, bind group or pipeline created); ignored bench
  `cloud_weather_cost_at_1440p` (clouds and map ms, held and in transition, against 0.7 ms).

## Haze and rain from the atmosphere tables (`aerial_from_tables`)

On a frame that draws the physical sky (the atmosphere tables: Desktop High and Ultra on Earth,
any HDR single-sample frame on another planet), the sky shades from the sky-view table and the
ground from the aerial-perspective table. By default two things still split them at the horizon:

- the aerial table ends at 32 km, so ground farther out keeps the 32 km haze while the sky's last
  row holds the whole path through the air;
- the falling rain's or snow's extinction (`Weather::rates(&config).visibility_m`) reaches only the
  ground (forward pass, lite pass, shared terrain), with the analytic stand-in sky as its colour,
  and the sky stays as clear as on a dry day.

`RenderProfile::aerial_from_tables` (off in every preset, ADR-3294) moves both onto the tables:
past 32 km the ground's haze keeps thickening toward the sky's first row above the horizon, and the
extinction becomes one full-screen veil after the clouds over the sky, the clouds and the ground
alike, mixing by `exp(−σ d)` (`d` is the pixel's distance, the far plane for the sky) toward the
light the drops scatter: the average over the whole sphere of the horizon sky above, the lit
ground below and the sun's share, with a drawn cloud deck greying and dimming all of it and
blocking the sun. So heavy rain under a deck dims the sky and the ground together. Every term is table radiance in cd/m² times the HDR target's pre-exposure,
the same units the forward pass writes. Frames without the physical sky do not change.

Cost per pixel, in texel loads: the full path reads two aerial slices (8 loads; 12 past 32 km);
the Mobile (lite) path reads one slice (4; 8 past 32 km); the veil adds 4 while something falls.
No froxel volume either way.

- `render.get_weather` adds `aerial_tables: { enabled, frame_mode, fetches_per_pixel: { aerial,
  aerial_past_range, veil }, seam: { off, on, far_m, extinction_per_m, sun_elevation_deg } }`.
  `enabled` is the profile switch (null without a `RenderSettings` resource); `frame_mode` is what
  an atmosphere frame of this profile draws (`off`, `full`, or `lite` on a lite-forward profile).
  `seam` is the horizon seam both modes give, from a CPU model of the tables for the current
  `TimeOfDay` (Earth's air, the eye 2 m up, the farthest ground 50 km out) and the current
  precipitation: `Σ |sky − ground| / Σ |sky|` between the sky's last row and the farthest ground
  row over 16 azimuths. 0 is seamless.
- `render.set_weather { aerial_from_tables: bool }` turns the switch on or off (with or without a
  weather change in the same call) and answers `aerial_from_tables` too. It is a runtime switch:
  `render.get_profile` still names the preset. Errors: a non-boolean answers `F0002`; an app
  without `RenderSettings` answers `F0003` and changes nothing.

```json
{ "method": "render.set_weather", "params": { "preset": "storm", "aerial_from_tables": true } }
{ "method": "render.get_weather" }
```

To check it by eye, take a screenshot with the switch off and on at the same frame; the horizon
seam on the image is `regia_render::horizon_seam::measure_horizon_seam` on a linear readback and
its sky mask. The maintainers' plates come from `REGIA_AERIAL_PLATES=<dir> cargo test -p regia_render
--test aerial_tables` (off | on, noon clear, noon heavy rain, sunset).

## Sky tables under a moving sun (`sky_update_hz`)

The atmosphere tables are integrated on the CPU. A moving sun, a climbing camera or a changed
planet parameter needs new ones, and building a whole set takes far longer than one frame should.
`RenderProfile::sky_update_hz` spreads that work: each update is integrated in strips of table rows
over one period (`1 / sky_update_hz` seconds), and three sets of tables rotate. The frame reads a
blend of the two newest complete sets while the third is being built. 8 in the interactive presets,
0 in the offline ones; 0 rebuilds the tables whole on every change.

- **When a change arrives.** From rest, a new set is complete one period plus a frame after the
  change (about 0.125 s at 8 Hz), and the picture reaches it one period later: it converges about
  0.25 s after the change at 8 Hz. Under a sun that keeps moving the picture trails it by those two
  periods.
- **Jumps.** More than 5° of sun elevation or 500 m of camera height since the newest set, a planet
  parameter changed by more than a quarter of its value, other planet radii, or a switch between
  air and no air rebuilds the tables at once instead (a time-of-day scrub, a teleport, a planet
  change).
- **Cost.** A frame integrates its share of the period, by march steps rather than rows, so a set
  over N frames costs about 1/N of a whole build per frame (at most a third after a hitch). While a
  blend is running, about 390 KB of tables are uploaded per frame; at rest nothing is built or
  uploaded. With the asynchronous sky (the runtime renderer) the strips are integrated on its
  worker thread. The `sky_amortised_step` and `sky_strip` tracing spans show both sides.
- **Where it applies.** The runtime renderer, and any renderer the host gives frame steps with
  `FrameRenderer::set_sky_dt`. Offline captures and complete frames count the rate as 0, so their
  tables are always whole.

- `render.get_weather` adds `sky_update: { rate_hz, max_hz, state }`. `rate_hz` is the profile value
  (null without a `RenderSettings` resource). `state` is null before a renderer exists, otherwise
  `{ active_hz, sets_completed, jumps, newest_set_age_s, strips_done, strips_total, blend }`:
  `active_hz` is the rate in force (0 when it does not apply), `sets_completed` counts sets finished
  in strips and `jumps` the changes rebuilt at once, `newest_set_age_s` is the time since the newest
  set completed, `strips_done` of `strips_total` table rows of the set being built are done (both 0
  when none is), and `blend` runs from 0 to 1 toward the newest set.
- `render.set_weather { sky_update_hz: 0..=60 }` changes the rate (with or without a weather change
  in the same call) and answers `sky_update_hz` too. It is a runtime value: `render.get_profile`
  still names the preset. Errors: anything but an integer from 0 to 60 answers `F0002`; an app
  without `RenderSettings` answers `F0003` and changes nothing.

```json
{ "method": "render.set_weather", "params": { "sky_update_hz": 4 } }
{ "method": "render.get_weather" }
```

To wait for a settled sky before a screenshot, poll `render.get_weather` until `strips_total` is 0
and `blend` is 1.

## Weather volumes

A `WeatherVolume` component (`regia_vfx::weather`, ADR-14625) gives a place its own weather: a
dust front, a storm cell over a valley, clear air inside a crater. Put one on an entity with a
`GlobalTransform`, like a [post volume](post-volumes.md):

- `shape`: `Box { half_extents }`, `Sphere { radius }` (local space; the entity scale stretches
  it) or `Unbound` (everywhere, for a level-wide weather a smaller volume overrides). A box with a
  zero half extent or a sphere of radius 0 encloses nothing and weighs 0 everywhere.
- `blend_m`: meters **inside** the surface over which the camera's weather moves to the volume's.
  The weight is 0 on and outside the surface, 1 from `blend_m` inside it inward, and a smoothstep
  of the depth between. So a front drawn at the volume's edge is where the change starts, and the
  volume's state is reached exactly `blend_m` past it. 0 is a hard edge.
- `state`: the `WeatherState` inside (any preset or a game's own values).
- `priority`: overlapping volumes resolve by priority. Tiers apply from the lowest priority to the
  highest: within a tier the states are weight-averaged, and the result moves toward that average
  by the tier's total weight (capped at 1). A higher-priority volume the camera is fully inside
  therefore wins outright, and partly inside it mixes over what lies below. The precipitation kind and the genus switch to
  the tier's heaviest volume at half weight. Equal priorities resolve by entity order.
- `enabled`: a disabled volume weighs nothing.

`WeatherPlugin` samples the volumes each `PostUpdate`, after transform propagation and before the
cloud driver, at the eye of the window camera with the lowest `order`. A game can pin another
point with the `WeatherVolumeProbe { eye: Some(point), .. }` resource (a dedicated server, a
cutscene rig). `WeatherPlugin` inserts a default probe (following the camera) unless one is
already there, and the probe reports what each update sampled. Steady frames make no heap
allocation. The sample reads the transforms propagated this frame, so a volume or camera moved
this frame changes the weather this frame.

`Weather::current()` and `Weather::rates(&config)` then give the weather at the camera, so the
clouds, the rain and snow, the surfaces and the wind near the ground all follow it.
`Weather::global_current()` and `Weather::global_rates(&config)` give the weather outside every
volume. Transitions (`transition_to`, `render.set_weather`) change the global weather only, and
start from it, not from the camera's. The cloud clock and wind drift follow the global wind, so
walking into a windy volume does not move the cloud field. While the camera is partly inside a
volume (in its blend band), the cloud layer gets the stepped values, as during a transition. Once
every volume is fully in and the global weather is settled, the values are exact. Without volumes
everything is as before, bit for bit.

```rust
use regia::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;
use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};
use regia_vfx::{PrecipitationKind, WeatherState};

fn spawn_dust_front(mut commands: Commands) {
    let dust = WeatherState {
        coverage: 0.15,
        wind_m_per_s: [16.0, 4.0],
        temperature_c: 38.0,
        gustiness: 0.9,
        precipitation_kind: PrecipitationKind::Auto,
        ..WeatherState::CLEAR
    };
    commands.spawn((
        WeatherVolume {
            shape: WeatherVolumeShape::Box { half_extents: [600.0, 120.0, 40.0] },
            blend_m: 30.0,
            state: dust,
            priority: 1,
            ..WeatherVolume::default()
        },
        Transform::from_translation(Vec3::new(0.0, 0.0, 400.0)),
    ));
}
```

The volume is a reflected component. Scenes save it with the entity, and a game can still spawn
it from its own data. The editor draws a box as twelve edges and a sphere as three circles in
the edit view. Game view and a possessed camera draw none.

- `render.weather_volumes { point? }` → `{ active, eye, eye_source, volumes: [{ entity, enabled,
  shape: { kind, half_extents?, radius? }, blend_m, priority, weight_here, state }], contributing:
  [{ entity, priority, weight }], global, local }`. `global` is the weather outside every volume
  (null without a `Weather` resource). Without `point` the answer is what the renderer uses:
  `eye` is the point the last update sampled (the probe's pinned eye, else the active window
  camera's; `eye_source` is `probe` or `camera`), `contributing` lists the volumes that reached it
  with their weights in blend order (`priority` is null for one despawned since), and `local` is
  `Weather::current()`. `weight_here` is measured now at that eye. The sample that writes `local`
  and `contributing` runs after transform propagation, so a camera or volume moved this frame is
  in `local` on that same frame. Before the first
  update, or without a `WeatherVolumeProbe`, the eye is the camera now and `contributing` is
  measured now (`eye_source` `camera`, or `none` without one). With `point` every value is
  measured now at that point (`eye_source` `point`). Sampling changes nothing. A `point` that is
  not three finite numbers, or an unknown field, answers `F0002`.

```json
{ "method": "render.weather_volumes" }
{ "method": "render.weather_volumes", "params": { "point": [0.0, 2.0, 380.0] } }
```

Checks: `regia_vfx/tests/weather_volumes.rs` (a camera walking into a box reaches its state at
`blend_m` inside the edge, and leaving restores the global weather exactly; overlaps resolve by
priority and swap with it; a global transition inside a volume starts from the global weather;
disabled volumes and texture cameras do nothing), `regia_vfx/tests/weather_volumes_alloc.rs`
(no heap allocation on steady frames inside four volumes or walking through their blend bands),
unit tests in `regia_vfx::weather::volumes` (weights, empty and inverted shapes, tiers, rates), and
`regia_agent::weather_volumes` (weights, blend order, the local weather the renderer reads,
F0002).

## Lightning (ADR-16458)

Nothing flashes until a caller starts a strike. There is no thunder. `Weather::strike` (or the
agent call below) starts one cloud-to-ground bolt on the frame it is called, when that call
happens before `PostUpdate`. The flash, the emissive bolt and a short point light last
`duration_s` seconds of game time and then are gone. At most eight strikes are live; a ninth
ends the oldest.

The bolt's shape is a pure function of the strike and its `seed` (SplitMix64, then midpoint
displacement and coarser branches). Equal strikes produce an equal `geometry_hash` on every
platform. The flash is a sum of return strokes, each decaying as `1 / (1 + (Δt / τ)²)`, faded
over the last quarter of `duration_s` and exactly zero from then on.

While a strike is live, the HDR sky, the cloud ambient and the fog's in-scatter gain the flash
radiance, strongest toward the bolt. Surfaces gain a shadowless fill of `π × radiance` from
that source, combined with the sky body's fill by illuminance. An airless level ignores the
flash. The LDR sky path does not add it. The bolt casts no shadow and does not light rain or
snow. Strikes are outside the `VfxScene` flash-start gate.

`render.get_weather` adds `lightning`: `{ strikes: [{ id, seed, age_s, duration_s, envelope,
geometry_hash }], sky_flash }`. `sky_flash` is null until the next frame's driver has written
it. `strikes` is empty when nothing is live.

`render.weather_strike` starts one strike and answers `{ id, strike, channel_top,
light_position, peak_sky_radiance, vertices, triangles, geometry_hash }`. It creates `Weather`
from the current cloud layer when there is none. The same object is accepted as `render.set_weather`'s
`strike` field; the set result then includes `strike`. A bad strike answers `F0002` and changes
nothing, including when it arrives on `render.set_weather`.

Fields (defaults in parentheses):

- `position` (required): where the bolt meets the ground, `[x, y, z]` world meters.
- `seed` (0): integer seed of the bolt and of the stroke times.
- `intensity` (40): peak illuminance from the sky, lux. Radiance is `intensity / π`.
- `duration_s` (0.4): seconds until the flash, bolt and light are gone. Must be above 0.
- `color`: linear RGB tint, normalized to unit luminance.
- `cloud_base_m` (1500): height of the cloud base above `position`, meters.
- `bolt_radius_m` (0.8): radius of the main channel, meters. Branches are half as thick.
- `bolt_radiance` (1e6): peak surface radiance of the bolt, cd/m².
- `detail` (6): midpoint-displacement levels of the main channel, clamped to 1..=8.
- `jaggedness` (0.3): how far each midpoint moves across its segment, as a fraction of its length, clamped to 0..=1.
- `branches` (4): branches off the main channel, at most 12.
- `strokes` (3): return strokes, clamped to 1..=8.
- `light_lumens` (2e9): peak luminous power of the bolt's point light. 0 draws no light.
- `light_radius_m` (3000): influence radius of that light, meters.

```json
{ "method": "render.weather_strike", "params": { "position": [0.0, 0.0, 2000.0], "seed": 7 } }
{ "method": "render.set_weather", "params": { "preset": "storm", "strike": { "position": [0.0, 0.0, 0.0], "seed": 1 } } }
```

Checks: `regia_vfx/tests/lightning.rs` (bit-equal geometry, the pinned hash, the envelope, a
strike that lights its frame and is gone after `duration_s`), `regia_vfx/tests/lightning_frame.rs`
(GPU: the strike frame is brighter than the frames before it and the frame after the duration
is back at that baseline; skipped when no device comes up), `regia_render` `sky_flash_tests`
(zero flash adds nothing; a flash lights the sky rows, the fill and the ambient; two fills
combine by illuminance), `regia_scene` `sky_flash_sanitizes_its_radiance`, and
`regia_agent::weather` (the hash is stable across ids, `render.set_weather`'s `strike` matches
it, a bad strike answers `F0002` and leaves `Weather` absent).

## Dust and ash (ADR-16458)

Nothing dry falls until `precipitation_kind` is `dust`, `ash` or `custom:N`. `auto`, `rain`,
`snow` and `sleet` are water and draw no motes. There is no new method: `render.set_weather`,
`render.get_weather` and `render.precipitation` grow fields.

A dust, ash or custom weather drops no water and does not wet surfaces. Its loading is
`precipitation²` (`rates.particulate`, `0..1`). Extinction is `3.912 × precipitation² /
visibility_m` of the look. The fog stays the air's grey; the look's tint colors the motes.

Looks live in `config/weather.ron` (format v2) under `particulates`:

- `dust` (default): visibility 500 m, tint `[0.55, 0.42, 0.28]`, fall 0.4 m/s, size 1.5 mm, opacity 0.6.
- `ash` (default): visibility 800 m, tint `[0.25, 0.25, 0.25]`, fall 0.8 m/s, size 3.0 mm, opacity 0.8.
- `custom`: a list. `custom:N` uses entry `N`.

A v1 file still loads. `regia upgrade-project` rewrites only `format_version`. A preset that names
`Custom(N)` past the list is refused at load. At run time a handle past the list uses the dust
look. `render.set_weather` rejects `custom:N` past the list with `F0002` and changes nothing,
including the weather that was already set.

Motes use the snow budget and the flake draw, after the flakes. With loading 0 the instance count
stays the flake count. `render.get_weather` `rates` includes `particulate`, and
`precipitation_kind` is the label (`dust`, `ash`, `custom:N`, or a water name).
`render.precipitation` `drawn` and `wanted` include `particulates`. Hail is still rejected.

```json
{ "method": "render.set_weather", "params": { "precipitation_kind": "dust", "precipitation": 1.0 } }
{ "method": "render.set_weather", "params": { "precipitation_kind": "custom:0", "precipitation": 0.5 } }
```

Checks: `regia_vfx` weather model tests (a particulate thickens the air and drops no water; a blend
keeps the loaded look), `regia_vfx` weather config tests (a v1 file loads, looks validate, a
`Custom` past the list is refused), `regia_vfx` precip tests (`a_dust_storm_draws_motes_and_no_water`),
`regia_agent::weather` (`set_takes_the_particulate_kinds`: dust and ash set, `custom:0` past an
empty list answers `F0002` and leaves the weather), and the format corpus fixture `weather/v2.ron`.
