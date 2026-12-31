# Aircraft: surfaces, thrust, gear, trim

Read, fly and trim fixed-wing aircraft in a running app (`regia_physics::aero`, ADR-3374). Each aircraft is
an entity with an `AircraftController` (one dynamic body, its surfaces, engines and gear) and an
`AircraftInput`. These calls need `regia_physics::PhysicsPlugin` and `regia_framework::aircraft::AircraftPlugin`
(added after it). Without a physics world, or for an entity that is not an aircraft, they return `NOT_FOUND`
(`F0003`) with a hint.

Axes follow the engine (`docs/02-architecture.md` § 3): forward is the body's local −Z, right +X, up +Y.
Distances are meters, speeds m/s, forces newtons, angles in degrees in the answers (radians in code).

- **Positive pitch** raises the nose (pull back).
- **Positive roll** lowers the right wing: a right roll, which is a rotation about the forward axis (−Z).
- **Positive yaw** turns the nose right, and turns a steerable nose wheel right.

## The model

Each surface (wing panel, tailplane, fin) is a flat panel at its quarter chord. Every fixed step, before the
world steps, the air-relative velocity at the panel is `v + ω × r − wind`. Spanwise flow is dropped, and the angle of attack is
measured from the chord. Lift, drag and pitching moment act at the panel:

| Range | Lift | Drag | Moment |
|---|---|---|---|
| \|α_eff\| ≤ stall angle | `cl0 + a·α_eff`, `a = 2π·AR/(AR + 2)` | `cd0 + CL²/(π e AR)` | `cm0 + cm_δ·δ` |
| past the stall | held at the stall value, blended over `stall_blend_deg` into a flat plate `CN = cn90·sin α_eff`, `CL = CN cos α_eff` | `cd0 + CN sin α_eff` | center of pressure moving aft to mid chord |

Control surfaces deflect the trailing edge by `δ` (each `ControlLink` maps an input channel to a signed
deflection). That shifts the effective angle `α_eff = α + τ·δ` by the thin-airfoil flap effectiveness
`τ = 1 − (θf − sin θf)/π`, with `θf = acos(2·cf/c − 1)`, and adds `cm_δ = −½ sin θf (1 − cos θf)` per radian.
Lift past the stall angle always drops, and the stall flag is set while any wing panel's |α_eff| exceeds its
stall angle and that panel's airspeed is above `STALL_MIN_SPEED` (5 m/s). The tail damps rotation by itself: its air velocity includes `ω × r`.

Air density follows the ISA troposphere to 11 km and the isothermal layer above it, up to 20 km. Altitude is
`y − sea_level_y` of the `AeroEnvironment` resource, which also holds the wind. Engines push along their axis
with `throttle × ρ/ρ0 ×` either a constant-power propeller `min(static, η·P/V)` or a jet
`static × (1 − lapse·V/a0)`. Gear legs are spring-damper rays down the body's −Y, with rolling resistance,
wheel brakes, side grip and nose-wheel steering.

### Optional effects

Five effects are off by default (ADR-16843). A configuration turns each one on by itself, in `effects` and in an
engine's `propeller` (`docs/formats/aircraft-ron.md`). With all of them off the model above runs, bit for bit.

| Effect | What it does |
|---|---|
| `effects.downwash` | The wings shed a downwash angle `ε = factor · 2·CL/(π·AR)`, averaged over the wing area. `Tailplane` surfaces behind the wings meet the value shed `l/(V·dt)` fixed steps ago (rounded, at most 127), where `l` is the distance from the wings. |
| `effects.ground_effect` | One ray down from the center of mass measures the height `h` with the gear's layer filter. A wing or tailplane of span `b` keeps `1 − σ` of its induced drag and downwash, `σ = exp(−2.48·(2h/b)^0.768)`, and its lift slope rises to that of the aspect ratio `AR/(1 − σ)`. Nothing changes at two spans or more. |
| `effects.compressibility` | The lift slope becomes `2π·AR/(β·AR + 2)` and the moment `1/β` times itself, `β = √(1 − M²)`. `M` stops at `drag_rise_mach`, so nothing diverges at Mach 1. Wave drag `20·(M − Mcr)⁴` starts at `Mcr = drag_rise_mach − 0.108` and stops at `drag_rise_peak`. |
| `effects.stall_hysteresis` | Each surface separates over its stall angle and reattaches only under `stall angle − margin_deg`. |
| `engines[].propeller` | `slipstream`: surfaces inside the tube behind the disc meet air faster by the momentum-theory speed. `torque`: the airframe takes the reaction `P/Ω`, so a propeller that turns clockwise seen from behind rolls the aircraft left. `gyroscopic`: raising the nose with that propeller swings it right. |

Not modeled: P-factor (the thrust stays on the shaft at an angle of attack), the swirl of the slipstream, the
slipstream over the fuselage, downwash on fins, transonic and supersonic flow beyond the bounded drag rise,
other unsteady aerodynamics, fuel burn, and rotorcraft.

## Read every aircraft

`physics.aircraft` lists the aircraft in entity order. `entity` limits it to one.

```json
{}
→ { "count": 1, "wind": [0, 0, 0], "sea_level_y": 0, "aircraft": [ {
      "entity": 4294967310, "position": [0, 152.3, -2210.4], "linear_velocity": [0, 0.2, -49.8],
      "body_rates": [0, 0, 0], "heading_deg": 0.0, "pitch_deg": 2.1, "bank_deg": 0.0,
      "airspeed": 49.8, "alpha_deg": 1.9, "sideslip_deg": 0.0, "altitude": 152.3, "density": 1.207,
      "dynamic_pressure": 1497.0, "cl": 0.39, "cd": 0.036, "stalled": false, "thrust": 1820.0,
      "engines": [1820.0], "effects": null, "engine_effects": [null], "grounded_gear": 0, "on_ground": false,
      "input": { "pitch": 0.1, "roll": 0, "yaw": 0, "throttle": 0.7, "flaps": 0, "brakes": 0 },
      "applied_input": { ... }, "steps": 3600, "last_error": null, "error": null,
      "surfaces": [ { "name": "left wing", "kind": "wing", "alpha_deg": 2.9, "deflection_deg": 0.0,
                      "cl": 0.5, "cd": 0.019, "cm": -0.05, "lift": 4150.0, "drag": 155.0, "stalled": false,
                      "effects": null }, ... ],
      "gear": [ { "name": "nose", "grounded": false, "compression": 0, "normal_force": 0,
                  "friction_force": 0, "steer_deg": 0, "rolling_speed": 0 }, ... ] } ] }
```

- `alpha_deg` is the angle of attack at the center of mass: positive when the air comes from below the nose.
  `sideslip_deg` is positive when the air comes from the right.
- `cl` and `cd` are the whole aircraft's coefficients: aerodynamic force across and against the airflow over
  `q · S_ref`, where `S_ref` is the wing panels' area. They read 0 in still air.
- `body_rates` is the angular velocity in body axes: x pitch (+ nose up), y (+ nose left), z (+ left wing down).
- `input` is the entity's `AircraftInput` now; `applied_input` is what the last fixed step flew with, after
  clamping and including the assist's term.

An aircraft with an optional effect on also answers what each one did in the last fixed step:

```json
"effects": { "downwash": true, "ground_effect": true, "compressibility": false, "stall_hysteresis": false,
             "propeller": true, "wing_downwash_deg": 2.28, "downwash_delay_steps": 5, "ground_height": 3.1 },
"engine_effects": [ { "induced_speed": 7.9, "reaction_torque": [0, 0, 382.0], "gyroscopic_moment": [0, 0, 0] } ],
"surfaces": [ { "name": "tailplane", "effects": {
    "downwash_deg": 2.28, "ground_factor": 0.02, "slipstream_fraction": 0.5, "slipstream_speed": 15.2,
    "slipstream_lift": -40.0, "mach": 0, "compressibility_factor": 1, "wave_drag": 0, "separated": false } } ]
```

- `effects` names the effects that are on. `wing_downwash_deg` is the angle the wings shed in this step, and
  `ground_height` the measured height, `null` out of reach of the ray or with ground effect off.
- `surfaces[].effects.downwash_deg` is the angle this surface met, which was shed `downwash_delay_steps` steps earlier.
  `ground_factor` is `σ`. `slipstream_fraction` is the part of the span inside a slipstream, `slipstream_speed` the
  speed that slipstream adds there (m/s), and `slipstream_lift` the lift it added (newtons).
- A surface's `alpha_deg`, `cl`, `cd` and `cm` are those of the flow outside the slipstream; `lift` and `drag` are
  the whole surface's.
- `reaction_torque` and `gyroscopic_moment` are world-space moments in N·m. An engine without `propeller` answers `null`.

## Fly

`physics.aircraft_input { entity, pitch?, roll?, yaw?, throttle?, flaps?, brakes?, wind? }` changes the named
controls; the others keep their value. Values are clamped (pitch, roll and yaw −1..1; throttle, flaps and
brakes 0..1), and a non-finite one is refused with `F0002`. `wind: [x, y, z]` sets the world's wind, which
every aircraft shares. The answer is `{ entity, before, after, wind }`.

Gameplay flies a plane through input actions instead: an `AircraftBindings` component names one action per
channel (default `aircraft_pitch`, `aircraft_roll`, `aircraft_yaw`, `aircraft_throttle`, `aircraft_flaps`,
`aircraft_brakes`). An `AircraftAssist` component adds rate damping, `−gain × rate` on pitch, roll and yaw,
written fresh every fixed step so it never compounds.

## Trim

`physics.aircraft_trim { entity | ron, speed, altitude?, throttle?, flaps? }` solves steady straight flight
offline: wings level, no sideslip, no rotation, heading −Z.

- Without `throttle` it finds the pitch attitude, pitch input and throttle for **level flight**.
- With `throttle` it holds that throttle and finds the **flight-path angle**. At 0 that is a glide.

```json
{ "entity": 4294967310, "speed": 50, "altitude": 150 }
→ { "mode": "level", "speed": 50, "altitude": 150, "pitch_deg": 2.4, "alpha_deg": 2.4, "flight_path_deg": 0,
    "pitch_input": 0.12, "throttle": 0.68, "flaps": 0, "cl": 0.39, "cd": 0.037, "lift_to_drag": 10.5,
    "stalled": false, "iterations": 5, "residual": 3e-7, "gravity": 9.81 }
```

To level off, set the answer's `pitch_input` and `throttle` with `physics.aircraft_input`. A trimmed plane spawned
in this state holds altitude within 2 m and speed within 2 % for a minute with the stick fixed
(`regia_physics/tests/aircraft.rs`). Gravity is the world's.

With effects on, the solve uses the settled loads out of ground effect: the downwash of the trimmed state itself, the
slipstream of the trimmed throttle, and surfaces that have not stalled. It balances pitch only. A propeller's torque
still rolls the aircraft, and holding the wings level takes a roll input.

## Check a configuration

`physics.aircraft_config_check { ron }` parses and validates a `.aircraft.ron` (`docs/formats/aircraft-ron.md`)
without spawning anything:

```json
→ { "ok": true, "name": "trainer", "format_version": 2, "mass": 1000, "surfaces": 4, "engines": 1, "gear": 3,
    "effects": [], "load_source": "panels", "shell": null,
    "reference_area": 16.5, "static_thrust": 2600, "max_lift_to_drag": 11.6, "best_glide_alpha_deg": 5.6,
    "max_trimmed_lift_to_drag": 10.3, "trimmed_glide_alpha_deg": 6.9,
    "cl_max": 1.5, "stall_speed": 25.2, "warnings": [] }
```

`max_lift_to_drag` is the best `CL/CD` of the aircraft's own polar (controls neutral, no thrust);
`max_trimmed_lift_to_drag` is the best of its trimmed polar (the elevator set for zero pitching moment at each angle),
which is what a steady glide achieves. A large gap between them is trim drag: the tail is fighting a large static margin.
`stall_speed` is the sea-level speed at `cl_max`. `effects` lists the optional effects that are on. Warnings: `no_gear`, `no_engines`, `no_wing`, `shell_unused`.

## Errors

| Code | When |
|---|---|
| `F0003` | No physics world, or the entity has no `AircraftController`. |
| `aircraft_parse` | The `.aircraft.ron` text does not parse. |
| `aircraft_version` | The file's `format_version` is not 1 or 2. |
| `aircraft_invalid_config` | A field is out of range or not finite; the message names it (`surfaces[2].span`). |
| `aircraft_no_surfaces` | No aerodynamic surfaces, and the load source reads them (`panels` or `both`). |
| `aircraft_too_many_parts` | More than 16 surfaces, 8 engines, 8 gear legs, 64 shell boxes or 16 hinges. |
| `aircraft_trim_invalid_target` | Speed outside 1..1000 m/s, altitude outside −2000..20000 m, throttle or flaps outside 0..1. |
| `aircraft_trim_failed` | The Newton solve did not converge (too slow or too fast for steady flight). |
| `aircraft_trim_unreachable` | The trim needs a pitch input outside ±1 or a throttle outside 0..1. |
| `aero_shell_none` | The entity is an aircraft without a shell, or a body without `AeroShellBody`. |
| `aero_shell_plugin_missing` | The body needs `AeroShellPlugin`, which this app does not have. |
| `aero_shell_not_dynamic` | The body is static or kinematic. |
| `aero_shell_unknown_shape` | No shape in `AeroShapes` has that name. |
| `aero_shell_empty` | The body has no solid collider, or the shape has no triangles. |
| `aero_shell_open_surface` | The shape has a hole or an edge shared by other than two triangles. |
| `aero_shell_unsupported_shape` | A collider has no closed surface of its own (a plane or a heightfield). |
| `aero_shell_degenerate` | The shape has no volume or no area. |
| `aero_shell_non_finite` | A vertex or a pose is not finite. |
| `aero_shell_bad_index` | A triangle names a vertex that does not exist. |
| `aero_shell_too_many_triangles` | More than 65,536 triangles. |

An aircraft's own update can also record `aircraft_invalid_time_step` or `aircraft_chassis_missing` in its
`last_error` (the body was removed).

## Sample

`samples/flight_lab`: a 3 km runway and the trainer (`assets/trainer.aircraft.ron`). Run `flight_lab` to watch
the built-in autopilot take off, climb and level off at 150 m. Run `flight_lab --no-script` to fly it yourself
through the calls above. `flight_lab --glider` also releases a glider of plain boxes
(`assets/glider.aircraft.ron`) that flies on its shape alone. `tests/agent_smoke.rs` does the same through the agent protocol: take-off, climb, then
level-off with `physics.aircraft_trim`.

## Determinism

The update runs in `FixedUpdate`, inside `PhysicsStep`, before the world steps, in spawn order. The aircraft keeps its own buffers;
its own paths, with and without the optional effects, allocate nothing (`regia_physics/tests/aircraft_alloc.rs::the_owned_paths_allocate_nothing`). One 32-byte
allocation per update remains inside rapier 0.36 itself: each `PhysicsPipeline::step` `mem::take`s the body's modified-objects
list and the first `RigidBodySet::get_mut` after the step (ours, adding the forces) regrows it. Every per-step rigid-body
mutation in the crate pays the same (hover, ground vehicles); no public rapier API avoids it (ADR-3374). With the same build,
platform and inputs, two take-off runs give bit-identical worlds.
`regia_physics/tests/aircraft.rs` pins one take-off's digest on Linux x86_64. With `physics-cross-platform-determinism`
it pins one digest that every target must give (`the_take_off_digest_is_pinned_with_enhanced_determinism`). The flight
model takes its sines, cosines, arc functions, powers and exponentials from `regia_detsim::math`, not from the platform
libm, whose last bit differs between glibc, bionic and Apple's libm, so Linux, Windows, macOS and Android runs agree bit
for bit (ADR-10910; `aero::tests::the_flight_model_calls_no_platform_libm` keeps it that way). Without
`AircraftPlugin`, nothing in the physics schedule changes.

The downwash memory and the separation flags are simulation state. `Aircraft::snapshot` copies them with the body's
pose and velocities, and `Aircraft::restore` puts them back, so a restored aircraft in the air flies the same bits as
the original. The snapshot lives in memory; there is no file format for it.

## Loads from the shape

A body can take its lift and drag from its own shape instead of from panels placed by hand (`regia_physics::aero::shell`,
ADR-16960, ADR-16987). It works for aircraft and for any other dynamic body.

The engine scans closed triangle parts, convex parts or boxes into:

- **Patches** (at most 256): pieces of the outer surface with a center, an outward normal, an area, the thickness of the
  body behind them and a `condition` (1 is whole; it does not change the loads yet). Faces buried between parts that touch
  or overlap are dropped, and so are the walls of sealed cavities.
- **Sections**: groups of surface samples on a thin part of the outer shape, such as a wing, a fin or a plate (ADR-17097).
  Thin-section lift blends smoothly into bluff plate pressure as thickness-to-width ratio moves across `0.15..0.40` and as
  opposite-surface alignment moves across `0.85..0.98`. A wing that runs through a fuselage bridges smoothly across solid
  gaps (`1.50..2.50` chords) and joins into one section when the gap is narrower.

An aircraft chooses its load source in `config.shell` (`docs/formats/aircraft-ron.md`):

| `source` | Loads |
|---|---|
| `panels` | The surfaces. The default: an aircraft without a `shell` entry flies the same bits as before. |
| `shell` | The outer shape alone. |
| `both` | The surfaces and the shape. Patches that lie on a surface are marked `covered` and give no load, so the region counts once. The surfaces then act as wings and controls, and the shape gives the body's drag. |

Wind, altitude and pause act on the shape as they do on the panels, and the hinge angles are part of
`Aircraft::snapshot`.

### Build, check, fly

This glider has no panels. The `elevator` box turns about its hinge with the pitch input; the engine turns its patches and
does not scan the shape again.

```ron
(
    format_version: 2,
    name: "box glider",
    config: (
        mass: 300.0,
        center_of_mass: (0.0, 0.0, -0.5),
        inertia: (500.0, 1300.0, 900.0),
        fuselage_half_extents: (0.2, 0.25, 2.675),
        surfaces: [], engines: [], gear: [],
        shell: (
            source: Shell,
            boxes: [
                (name: "fuselage", center: (0.0, 0.0, 0.475), half_extents: (0.2, 0.25, 2.675)),
                (name: "wing", center: (0.0, 0.35, -0.2), half_extents: (5.4, 0.015, 0.5),
                 rotation: (0.052335956, 0.0, 0.0, 0.998629535)),
                (name: "tailplane", center: (0.0, 0.2, 2.9), half_extents: (1.5, 0.01, 0.25)),
                (name: "elevator", center: (0.0, 0.2, 3.3), half_extents: (1.5, 0.01, 0.15),
                 hinge: Some((origin: (0.0, 0.2, 3.15), axis: (1.0, 0.0, 0.0),
                              controls: [(channel: Pitch, max_deflection_deg: -20.0)]))),
                (name: "fin", center: (0.0, 0.8, 2.9), half_extents: (0.01, 0.55, 0.4)),
            ],
        ),
    ),
)
```

1. **Check** the text with `physics.aircraft_config_check { ron }`. The answer adds `load_source` and
   `shell { boxes, patches, sections, hinges, area, covered_patches }`. The warning `shell_unused` says the file has boxes
   but its source is `Panels`.
2. **Trim** it with `physics.aircraft_trim { ron, speed: 30, throttle: 0 }`. A negative `flight_path_deg` is the glide angle.
3. **Fly** it: spawn it (`spawn_aircraft` in code, or start `flight_lab --glider`, which releases such a glider at 1500 m),
   steer it with `physics.aircraft_input` and read it with `physics.aircraft`.
4. **Look** at the loads with `physics.aero_shell`, and at the picture with `physics.debug_draw { kinds: ["aero"] }`: patch
   normals, section outlines, the center of lift and the center of mass.

A glider that pitches up and falls over has its center of mass too far back. Move the mass forward, or give it a larger
tail. `center_of_lift` behind `center_of_mass` is the stable order.

### Read and change the shape's loads

`physics.aero_shell { entity, limit? }` reads one aircraft or body. `patches` lists the strongest `limit` patches (0..256,
default 32) with their `force`; `truncated` says whether there are more. Points are in body space, except the keys that end
in `_world`. `center_of_lift` is null when the net force is small against the forces that make it up, because no point then
describes it.

`physics.aero_shell_set { entity, source?, shape?, parasite_drag_area?, reference_area? }` changes it:

- On an **aircraft**, `source` is `panels`, `shell` or `both`. The two areas override the file's; null removes the override.
- On any other **dynamic body**, `source` is `shell` or `off`. The shape comes from the body's solid colliders, or from
  `shape`, a name in the `AeroShapes` resource. In code, insert an `AeroShellBody` component.

The shape is scanned before anything changes, so a refused call leaves the body as it was. The change lasts until the app
closes; it is not written to a scene or a file. Bodies other than aircraft need `regia_framework::aircraft::AeroShellPlugin`,
which `AircraftPlugin` adds.

### What does not change the load

The shape decides the loads, not the way it was put together. `crates/regia_physics/tests/aero_invariance.rs` checks this on
random bodies of 1 to 40 parts in random flows, and states how closely each line holds.

- **Cutting a part.** Pieces that touch give the load of the part they came from. The faces between them carry nothing.
- **A sealed cavity.** A hollow body flies like a solid one. Once the cavity is open to the outside air, its walls count.
- **The material.** Density and mass change the acceleration, not the load.
- **The order** of the parts and of their triangles. The result is the same to the last bit.
- **Position and heading in the world.** Turn the body and the flow together, and the load turns with them.
  A body turned within its own axes and scanned again keeps its loads within 5 % on the default invariance suite
  (ADR-17097).
- **Left and right.** A mirrored body in a mirrored flow gets the mirrored load.
- **Size.** Twice the size in the same flow gives four times the force and eight times the torque.

So build a body from as many parts as is handy. To change its loads, change its outer shape.

### The load model

Every patch uses the velocity of its own point, spin included, so the flow itself slows a rotation.

| Where | Load | Coefficient | Source |
|---|---|---|---|
| Section, attached flow | lift slope | `2π·AR/(2 + √(AR² + 4))`, `AR` across the local flow | Helmbold, 1942 |
| Section, attached flow | induced drag | `CL²/(π·0.9·AR)` | lifting-line theory |
| Section, past the stall | force along the normal | `(1.11 + 0.018·AR)·sin α` | Viterna and Corrigan, 1982 |
| Section, stall | start of the change, over 0.17 in `sin α` | `sin α = 0.21 + 0.4/(1 + AR²/2)` | own choice; short plates stall late (Winter, NACA TM-798) |
| Section | place of the load | a quarter chord upwind, at the element when broadside | thin-airfoil theory |
| Other patches | pressure, side that meets the flow | `0.66·cos²θ` | shape from impact theory, values set by a cube's and a sphere's measured drag (Hoerner) |
| Other patches | suction, side that trails | `0.34·cos²θ` | same |
| All patches | skin friction | `0.004` | turbulent plate friction (Hoerner) |

Limits: subsonic flow, no lift from camber at zero angle, no shielding of one surface by another, no wake. A hinge turns
the patches of its own box but not the outline of their section. A patch that lies across the edge of a panel counts to the side
that holds its center, so areas near that edge are approximate. A square-edged box drags by the height of its edge: keep wing
boxes thin (3 cm on a 1 m chord glides, 10 cm does not).

The scan lays its lattice along the body's own axes, while thin sections are grouped directly from the surface samples'
opposite-surface thickness rays and blended continuously into bluff pressure across thickness ratio, surface opposition
and solid-bridge gaps (ADR-17097). Residual sampling differences when a shape is built at another angle to its own axes
stay within 5 % across the default 48-body suite; very thin air gaps narrower than one lattice cell can still close on an
axis-tilted scan, so keep parts aligned with the body's axes when exact comparison across versions is required.

### Air and water

The same shell load model runs in air, in water, and across the free surface (`regia_physics::aero::{fluid,entry}`,
`regia_framework::fluid_water`, ADR-17126). A world without water takes the air path directly with one branch and
identical bits.

- **Sampling seam.** `FluidSampler` (`regia_physics::aero::fluid`) accepts a batch of world-space points and writes
  `FluidSample { density, flow_velocity, surface_height, surface_normal }` without allocating. `regia_framework::fluid_water`
  provides the `WaterQuery` adapter (spec 87 § 4) and fills the `FluidStepInput` resource before `drive_aircraft` and
  `drive_shell_bodies`, keeping `regia_physics` independent of `regia_terrain`.
- **Submerged share and hydrostatics.** Each patch computes its geometric half-extent along the local upward surface
  normal from its surface second moment (`spread`), giving a smooth submerged share across the free surface without a
  jump. Integrating hydrostatic gauge pressure `ρ g max(0, depth)` over each patch (including curved-patch normal
  moments and center-of-pressure torque) sums over any closed shell to the weight of the displaced liquid.
- **Hydrofoils and submerged fins.** Each patch's dry share runs the aerodynamic load equations at air density and wind;
  its wet share runs the same equations at the sampled liquid density and flow velocity. Submerged wings become
  hydrofoils and submerged hinged fins steer naturally without scripted torque.
- **Water entry and added mass.** Growing wetted waterplane area with Wagner (1932) free-surface pile-up produces an
  upward slamming impulse at the wetted centroid, capped by both a slamming pressure limit and a 6-DOF inelastic energy
  limiter so water entry never adds kinetic energy. Directional added mass and added inertia, waterline hydrostatic
  stiffness, and smooth free-surface radiation damping are solved implicitly at the fixed step, keeping bodies much
  lighter than water (down to relative density 0.05) stable at rest.
- **Deterministic step input and server replication.** Identical `FluidSample` slices always produce bit-identical loads
  and step outputs across thread counts. When water on a networked host is not deterministic (for example visual waves
  that differ across peers), the server must replicate per authoritative shell entity either a local waterplane
  (`density`, `surface_height`, `surface_normal`, `flow_velocity` — 32 bytes/body/tick) or the per-patch `FluidSample`
  batch (up to 256 patches) into `FluidStepInput` so clients replay the exact same inputs.

`physics.aero_shell` reports the fluid breakdown per section, per patch, and on the whole body (no new RPC method):

| Field | Location | Units | Frame / notes |
|---|---|---|---|
| `submerged_share` | top level, `sections[]`, `patches[]` | dimensionless (`0..=1`) | Area-weighted submerged fraction (`0` in air, `1` fully submerged) |
| `density` | `sections[]`, `patches[]` | `kg/m³` | Effective fluid density (`~1.225` in sea-level air, `1000` in fresh water, `1025` in sea water) |
| `hydrostatic_force` | `sections[]`, `patches[]` | `N` (`[x, y, z]`) | Body-space hydrostatic buoyancy pressure force |
| `hydrostatic_force` | top level | `N` (`[x, y, z]`) | World-space summed hydrostatic buoyancy force |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
physics.aero_shell {"entity": 4294967310, "limit": 8}
physics.aero_shell_set {"entity": 4294967310, "source": "both"}
physics.aircraft {"entity": 4294967310}
physics.aircraft_config_check {"ron": "(format_version: 2, name: \"trainer\", config: ())"}
physics.aircraft_input {"brakes": 0.0, "entity": 4294967310, "pitch": 0.2, "throttle": 1.0}
```
