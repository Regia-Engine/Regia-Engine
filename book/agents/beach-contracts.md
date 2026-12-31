# Beach contracts

What a game may rely on for floating bodies, wet sand, surf sound and the underwater mix. Until the
alpha, nothing on this page changes without a line in the release notes. Every table below is compared
with the code by a test. The clock and offline render contracts are in [Rendering out](render-out.md).

`agent.guide {"topic": "beach_contracts"}` returns the short form.

## Density to buoyancy

A model can ship a physics sidecar beside its glTF: `assets/props/log.glb` reads
`assets/props/log.physics.json`. Each entry of `bodies` holds two optional numbers. The physics sidecar
density field is `density`.

| Field | Unit | Meaning |
|---|---|---|
| `density` | kg/m³ | Density of the solid body |
| `mass` | kg | Mass of the whole body |

One rule turns them into the body's density. The beach lab, `physics.tincal_import` and the normal asset
path (`AuthoredCollision`) all use it (`regia_asset::physics_sidecar`).

| `mass` | `density` | Result |
|---|---|---|
| given | absent | `mass / volume` |
| given | given | `mass / volume`; a gap above 5 % of the larger mass is reported |
| absent | given | `density` |
| absent | absent | refused |

JSON `null` counts as absent. The volume is that of the body's collision shapes; the lab uses the body's
own `volume` field. No reader replaces a refused value with a default of its own:

| Code | When |
|---|---|
| `physics_sidecar_density_missing` | Neither field is present |
| `physics_sidecar_density_not_positive` | Either field is zero, negative or not finite, even when the other one is usable |
| `physics_sidecar_density_not_a_number` | Either field is not a JSON number |
| `physics_sidecar_volume` | `mass` is given and the volume is not positive |
| `physics_sidecar_read` | The file exists and cannot be read |
| `physics_sidecar_format` | The text is not JSON, or its format string or `bodies` is wrong. JSON has no NaN, so a bare `NaN` ends here |
| `physics_sidecar_body` | Several bodies, and none is named after the model file |

`physics.tincal_import` and `beach_lab.load` keep their own error codes for the same refusals
([Water](water.md), [Beach lab](beach-lab.md)).

**On the asset path.** A dynamic body with `AuthoredCollision` gets the density on its `Collider`, so
`Mass::Auto` gives it the sidecar's mass; `Mass::Explicit` still wins. The result is the component
`PhysicsSidecarStatus`: `Applied { density, mass_kg, mass_wins }` or `Failed { code, message }`. A failed
file logs a warning, the collider keeps the default density, and the body gets no floater.
`regia_framework::buoyancy::float_sidecar_bodies` then adds a `HullFloater` built from the collider, in sea
water (1025 kg/m³), unless the body already has a floater. The body floats with
`density / fluid density` of its volume under water. For fresh water set `HullFloater::fluid_density` to
1000.

Limits: the sidecar is read once, when the collider is made. Static and kinematic bodies and colliders on
child entities are not read. The center of mass comes from the collision shapes. A packaged Android build
does not carry the sidecar, so a body there keeps the default density.

## Wet sand

The engine darkens wet sand, so ship the dry color.

**Which wetness is read.** In beach mode the terrain shader reads the film in the blue channel of the
ground cover map. That film is `WetnessMask::wetness`. Beach mode needs two calls from the host:
`TerrainGpu::set_beach_water_y(Some(y))`, and a cover map packed by `wave_wet::cover_image`. No engine
system makes either call. Outside beach mode the shader reads the weather wetness of the frame.
The swash solver's `SwashWetnessMask` is for gameplay queries; terrain shading does not read it.

**When it dries.** Three laws exist, and only the first reads `tau_s`:

| Written by | Law after the water leaves | Default |
|---|---|---|
| `terrain.sand_wet_step` | `exp(-age / tau_s)` | `tau_s` 120 s |
| `terrain.wave_wet_step` | loses the share `rate * dt` each step; `rate` is 0.02 per second on flat ground, up to 0.08 on a slope | not `tau_s` |
| swash solver (`SwashWetnessMask`) | pore emptying over `wet_dry_seconds` | 300 s |

The first two write the same film. Drive a mask with one of them; the later call replaces the other's value.

**A texture authored already wet.**

| Where | What happens to the texture |
|---|---|
| Outside beach mode | Multiplied by `1 - 0.35 * wetness`, after surface weather darkens it: a texture painted wet is darkened twice |
| Beach mode | Not shown: the shader uses its own dry coral or rock color and darkens that |
| Meshes under wet weather | Multiplied by up to `1 - 0.5 * porosity * wetness`: a texture painted wet is darkened twice |

The texture lint reads container headers and does not decode pixels, so it cannot see a color that was
painted wet. There is no automatic check for it: compare the texture with dry sand by eye.

## Surf inputs

`regia_audio::surf::SurfEngine` takes two kinds of event. `push_shore` takes a `ShoreBreak`:

| Field | Unit | Range |
|---|---|---|
| `breaker_foam` | fraction | 0 to 1 |
| `shore_foam` | fraction | 0 to 1 |
| `distance_m` | meters, horizontal | 0 and up |
| `azimuth` | radians, world | any |

`push_bore` takes a `BoreEvent`:

| Field | Unit | Range |
|---|---|---|
| `breaking` | sensor units | 0 and up, 3.6 is one unit of drive |
| `swash` | sensor units | 0 and up, 3.6 is one unit of drive |
| `foam` | sensor units | 0 and up, 6.5 is one unit of drive |
| `distance_m` | meters, horizontal | 0 and up |
| `azimuth` | radians, world | any |

Shore foam is a fraction and bore values are not: a strong bore is a few units. The engine squares
`breaker_foam` into breaking, passes `shore_foam` on as foam, and uses `0.35 * shore_foam` as swash. The
push calls do not clamp. A value that is not finite, or an energy below zero, counts as 0.

**Sectors.** There are eight sectors of π/4 radians. Sector 0 is centered on azimuth 0, so it covers
-π/8 to π/8. In each sector the strongest breaking, swash and foam and the nearest distance win; they do
not add up. Azimuth 0 is the center of the stereo image and π/2 is right.

**Queue.** At most 8 events of each kind wait for `publish`; the ninth drops the oldest. `publish` does
not empty the queue: call `clear_inputs` before the next set.

## Surf levels

`SurfLevels`, also returned by `audio.surf_levels`, describes the last enabled block of 128 samples:

| Field | Range | Meaning |
|---|---|---|
| `enabled` | true or false | The published configuration was enabled |
| `near` | 0 to 1 | `1 / (1 + (d / 7)²)²` for the nearest heard distance `d` in meters: 1 at the ear, 0.25 at 7 m, 0 without events |
| `far` | 0 to 1 | `1 - near` |
| `wind` | 0 and up | Mean absolute wind sample, before the master gain |
| `breaking` | 0 and up | Breaking amplitude, summed over the sectors |
| `foam` | 0 and up | Foam amplitude, summed over the sectors |
| `swash` | 0 and up | Swash amplitude, summed over the sectors |

One unit of drive heard at distance 0 gives an amplitude of 0.91, and one sector never passes 2.24. Breaking
also falls with distance; foam and swash do not. The three amplitudes rise and fall over several blocks after
an input changes. Before any block
is rendered the levels are `enabled` true, `far` 1, and 0 for the rest.

## Underwater mix

The mixer snapshot is named `Underwater` (`regia_audio::UNDERWATER_SNAPSHOT`). The
`UnderwaterAudio` resource holds the mix:

| Field | Default |
|---|---|
| `enabled` | `true` |
| `snapshot` | `Underwater` |
| `low_pass_bus` | `World` |
| `low_pass_hz` | `700` |
| `reverb_buses` | `World`, `Ambience` |
| `reverb_send_db` | `-9` |
| `fade_secs` | `0.25` |

It follows the state of the listening camera, not the moment of crossing. On each update, after the
camera's water state is known and before audio is mixed, the snapshot is on when
`WaterCamera::is_underwater()` and `enabled` are both true, and off otherwise. So it switches on the update
that crosses the surface, a snapshot removed by game code comes back on the next update of the dive, and
clearing `enabled` during a dive takes it off. The change blends over `fade_secs`.
