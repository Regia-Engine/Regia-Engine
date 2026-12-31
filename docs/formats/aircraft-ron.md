# .aircraft.ron: fixed-wing aircraft v2

Library: `regia_physics::aero::asset` (`AircraftAsset::{from_ron, to_ron, validate, into_config}`,
`migrate_aircraft`, `AIRCRAFT_FORMAT_VERSION`, `aircraft_schema_fingerprint`, `aircraft_migration_sources`). Check without spawning:
agent method `physics.aircraft_config_check`; trim one: `physics.aircraft_trim { ron, speed }`. Guide page:
`book/agents/aircraft.md`. Decisions: ADR-3374, ADR-16843 for v2's optional effects, and ADR-16987 for v2's load source and
outer shape.

A `.aircraft.ron` is a named `AircraftConfig`. Every field has a default. The top level's are the sample
trainer's (`regia_physics::aero::trainer()`, `samples/flight_lab/assets/trainer.aircraft.ron`), and list items
default per field (`AeroSurface::default()`: a 10 m × 1.5 m flat wing, 15° stall; `EngineConfig::default()`;
`GearConfig::default()`). A file lists only what differs. Axes: forward −Z, right +X, up +Y, meters, kilograms, newtons.

```ron
(
    format_version: 2,
    name: "glider",
    config: (
        mass: 350.0,
        inertia: (600.0, 900.0, 400.0),
        parasite_drag_area: 0.15,
        surfaces: [
            (name: "wing", position: (0.0, 0.5, 0.1), span: 15.0, chord: 1.0, cl0: 0.3,
             controls: [(channel: Flaps, max_deflection_deg: 12.0)]),
            (name: "tail", kind: Tailplane, position: (0.0, 0.5, 4.5), span: 2.5, chord: 0.6,
             controls: [(channel: Pitch, max_deflection_deg: -20.0)]),
            (name: "fin", kind: Fin, position: (0.0, 1.0, 4.6), normal: (1.0, 0.0, 0.0), span: 1.0, chord: 0.8,
             controls: [(channel: Yaw, max_deflection_deg: -25.0)]),
        ],
        engines: [],
        gear: [(name: "skid", position: (0.0, -0.4, 0.0), brakes: false)],
        effects: (downwash: Some(()), ground_effect: true),
    ),
)
```

## Top level

| Field | Meaning |
|---|---|
| `format_version` | 2 for new files. A v1 file loads as it is, with the newer fields at their defaults. Another value fails with `aircraft_version`. |
| `name` | A display name; not empty (`aircraft_invalid_config`, field `name`). |
| `config.mass` | Kilograms, `> 0` and `≤ 1e7`. |
| `config.center_of_mass` | Body space, meters. The body origin is where the entity's `Transform` sits. |
| `config.inertia` | Principal moments about X (pitch), Y (yaw), Z (roll) through the center of mass, kg·m², each `> 0`. |
| `config.fuselage_half_extents` | The fuselage collider box, meters, each `> 0`. It is the only collider; the gear rays hold it off the ground. |
| `config.parasite_drag_area` | `CD·A` of everything that is not a surface, m², `0..=1000`, acting at the center of mass. |
| `config.surfaces` | 1 to 16 lifting surfaces (`aircraft_no_surfaces`, `aircraft_too_many_parts`). The list may be empty when `shell.source` is `Shell`. |
| `config.engines` | 0 to 8 engines. |
| `config.gear` | 0 to 8 landing-gear legs. |
| `config.ground_layers`, `config.query_layer` | The gear rays' layer filter, as `.vehicle.ron`'s: a `1 << index` mask and a query-matrix row (`< 32`). |
| `config.effects` | v2. The aircraft-wide optional effects (below); all off by default. |
| `config.shell` | v2. Where the loads come from, and the outer shape (below); the surfaces alone by default. |

## Surfaces (`AeroSurface`)

| Field | Meaning (range) |
|---|---|
| `name` | For reports. |
| `kind` | `Wing` (default), `Tailplane` or `Fin`. Only wings set the stall flag and give the reference area. |
| `position` | The aerodynamic center (quarter chord), body space. |
| `normal` | Lift direction at zero angle of attack, body space; not along −Z. `(0, 1, 0)` for a flat wing, `(1, 0, 0)` for a fin; tilt inward for dihedral. |
| `incidence_deg` | Rotation about the span axis, + leading edge up (`−30..=30`). |
| `span`, `chord` | Meters (`0.01..=200`, `0.01..=50`); area is `span × chord`. |
| `aspect_ratio` | `Some(ar)` (`0.1..=50`) for the lift slope and induced drag, or `None` for `span / chord`. Give each panel of a split wing the whole wing's. |
| `cl0`, `cd0`, `cm0` | Lift at zero angle (`−1..=1`), zero-lift drag (`0..=0.5`), quarter-chord moment (`−0.5..=0.5`). |
| `oswald` | Span efficiency `e` of the induced drag (`0.3..=1`). |
| `stall_angle_deg`, `stall_blend_deg` | Where attached lift peaks (`2..=40`) and the blend width into the flat plate (`0.5..=30`). |
| `flat_plate_cn` | Normal-force coefficient at 90° (`0.5..=2.5`). |
| `control_chord_fraction` | Control-surface chord over chord (`0.05..=0.9`). |
| `controls` | Up to 4 `(channel: Pitch \| Roll \| Yaw \| Flaps, max_deflection_deg)`: the trailing-edge deflection at a channel value of +1 (`±45`), positive adds lift along `normal`. The sum is clamped to ±45°. |

## Engines (`EngineConfig`)

| Field | Meaning (range) |
|---|---|
| `name` | For reports. |
| `position`, `direction` | Where the thrust acts and along which body axis (default forward `(0, 0, −1)`). |
| `static_thrust` | Newtons at full throttle, zero airspeed and sea-level density (`> 0`, `≤ 1e7`). |
| `model` | `Propeller(power: W, efficiency: 0.1..=1)`: `T = min(static, efficiency·power/V)`; or `Jet(speed_lapse: 0..=1)`: `T = static·max(0, 1 − lapse·V/340.294)`. Both scale with throttle and `ρ/1.225`. |
| `propeller` | v2. `Some(PropellerEffects)` turns on what a propeller does besides pulling; `None` (default) leaves the thrust alone. Refused on a `Jet`. |

### Propeller effects (`PropellerEffects`, v2)

| Field | Meaning (range, default) |
|---|---|
| `radius` | Meters (`0.05..=10`, 0.95). |
| `rpm` | Propeller shaft speed, constant (`100..=30000`, 2400). |
| `spin_inertia` | Moment of inertia of everything that turns with the shaft, about it, kg·m² (`0..=10000`, 1.5). |
| `clockwise` | Turns clockwise seen from behind (true). |
| `slipstream` | The surfaces inside the tube behind the disc meet faster air (true). |
| `torque` | The airframe takes the reaction to the shaft torque (true). |
| `gyroscopic` | The spinning propeller's gyroscopic moment acts on the airframe (true). |

## Effects (`AeroEffects`, v2)

Each one is off unless the file turns it on. `Some(())` takes the effect's defaults.

| Field | Meaning (range, default) |
|---|---|
| `downwash` | `Some((factor: 0..=2, 1))`: the wings' downwash meets the `Tailplane` surfaces behind them, after the time the air takes to get there in whole fixed steps. `factor` scales the lifting-line angle `2·CL/(π·AR)`. |
| `ground_effect` | `true`: near the ground, wings and tailplanes lose induced drag and gain lift slope with height over span. |
| `compressibility` | `Some((drag_rise_mach: 0.3..=0.95, 0.75; drag_rise_peak: 0..=0.5, 0.05))`: Prandtl-Glauert lift and moment up to the drag-rise Mach number, held above it, and a wave drag that stops growing at the peak. |
| `stall_hysteresis` | `Some((margin_deg: 4))`: a separated surface reattaches this many degrees under its stall angle. Greater than 0 and less than every surface's `stall_angle_deg`. |

## Loads from the shape (`ShellConfig`, v2)

| Field | Meaning (range, default) |
|---|---|
| `source` | `Panels` (default): the surfaces, as in v1. `Shell`: the outer shape alone; the surfaces give nothing. `Both`: the surfaces and the shape, where a region of the shape that a surface covers counts once, as the surface. |
| `boxes` | The outer shape, up to 64 `ShellBox`es, joined into one closed surface. Empty: the fuselage box. Not read with `Panels`. |
| `parasite_drag_area` | `Some(m²)` (`0..=1000`) adds drag to the shape's own. `None` (default) adds nothing: `config.parasite_drag_area` stands for body drag the shape already gives, so it is not read with `Shell` or `Both`. |
| `reference_area` | `Some(m²)` (`> 0`) for the reported coefficients; it changes no load. `None` (default): the wings' area, or the largest box face with `Shell`. |

### Boxes (`ShellBox`)

| Field | Meaning (range, default) |
|---|---|
| `name` | For reports. |
| `center`, `half_extents` | Body space, meters; half extents along the box's own axes (`0.001..=500`, 0.5). |
| `rotation` | Quaternion `(x, y, z, w)` of the box in the body (none). |
| `hinge` | `Some(ShellHinge)` turns the box with pilot input; up to 16 hinged boxes. |

### Hinges (`ShellHinge`)

| Field | Meaning (range, default) |
|---|---|
| `origin`, `axis` | A point on the hinge line and its direction, body space. A positive angle turns right-handed about `axis`: about +X, a trailing edge moves down. |
| `controls` | 1 to 4 `(channel, max_deflection_deg)`, summed as for a surface. |

The boxes carry loads only. They add no collider and no mass.

```ron
shell: (
    source: Shell,
    boxes: [
        (name: "fuselage", half_extents: (0.25, 0.3, 2.5)),
        (name: "wing", center: (0.0, 0.35, -0.2), half_extents: (5.4, 0.05, 0.5)),
        (name: "elevator", center: (0.0, 0.2, 2.8), half_extents: (1.5, 0.025, 0.15),
         hinge: Some((origin: (0.0, 0.2, 2.65), axis: (1.0, 0.0, 0.0),
                      controls: [(channel: Pitch, max_deflection_deg: -20.0)]))),
    ],
),
```

`samples/flight_lab/assets/glider.aircraft.ron` is a complete glider made this way. Shapes other than boxes are set at
run time with `Aircraft::set_shell_source`; the file has no field for a mesh.

## Gear (`GearConfig`)

| Field | Meaning (range) |
|---|---|
| `name` | For reports. |
| `position` | Strut mount, body space; the ray goes down the body's −Y. |
| `rest_length`, `wheel_radius` | Meters (`0.01..=20`, `0.01..=5`); the ray reaches their sum. |
| `stiffness`, `damping` | N/m (`1..=1e9`) and N·s/m (`0..=1e8`). |
| `steerable`, `max_steer_deg` | Turns with the yaw input, up to `0..=80`°. |
| `brakes` | Brakes with the brakes input. |
| `rolling_friction`, `brake_friction`, `lateral_friction` | `0..=1`, `0..=2`, `0..=3`. |

Every range check names the field, for example `surfaces[2].span` or `gear[0].stiffness`, with `aircraft_invalid_config`.

Migration: v2 adds `config.effects` and `engines[].propeller` (ADR-16843) and `config.shell` (ADR-16987).
`migrate_aircraft`, which `regia upgrade-project` runs, keeps the text of a v1 file and writes version 2. The newer
fields take their defaults, so the aircraft flies the same, bit for bit. A v1 file that already contains a v2
field is refused with `aircraft_parse`. A further shape change
needs a version bump and a migrator (spec 12 § 4a). The format is registered in `cargo xtask check-formats` and
`regia upgrade-project` as `aircraft`, and fuzzed by the `aircraft` target of `regia_agent`'s fuzz registry.
