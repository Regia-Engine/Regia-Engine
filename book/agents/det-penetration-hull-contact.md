# Lockstep penetration, ricochet and hull contact

Two rules for a lockstep game (ADR-10747), both stepped to the same bits on every peer:

- **Projectile penetration and ricochet** (`regia_detsim::projectile::step_armored`): a shot glances
  off a shallow hit and passes through a plate it can defeat, instead of stopping at its first
  contact. Read "Lockstep projectiles and aim" first.
- **Hover hull contact** (`regia_detsim::hover::host::HoverFleet::resolve_contacts`): hover hulls of a
  `HoverFleet` collide with each other and with static obstacles instead of driving through each
  other. Read "Hover step (lockstep)" first.

Neither changes a content format, the game wire or a sim version. `projectile::step`,
`ProjectilePool::step_all` and `HoverFleet::step_all` keep their bits: the `projectile_mix`,
`hover_fleet_terrain` and `ground_vehicle_mix` goldens do not move.

## Penetration and ricochet

A projectile kind gets a `PenetrationParams` next to its `ProjectileParams`, and every surface it can
hit gets an `Armor` (none: solid).

| Field | Meaning | Valid |
|---|---|---|
| `penetration_m` | Reference plate (resistance 1) the shot just defeats at normal incidence at `ref_speed_m_s`. 0: never penetrates. | 0 to 100 |
| `ref_speed_m_s` | The speed `penetration_m` is rated at. | above 0, at most 1e5 |
| `ricochet_angle_deg` | Grazing angle (from the surface) at or below which a hit glances off. 0: never. | 0 to 89 |
| `ricochet_restitution` | Share of the normal speed a ricochet keeps. | 0 to 1 |
| `ricochet_friction` | Share of the tangential speed a ricochet takes away. | 0 to 1 |
| `max_ricochets` | Ricochets allowed; a ricochet counts as a bounce in `ProjectileState::bounces`. | 0 to 65535 |

`Armor { thickness_m, resistance, ricochet }`: the plate's thickness along its normal (infinity:
solid), how hard it is relative to the reference plate (2: twice as hard), and whether a shallow hit
can glance off it (false for mud, water, sandbags). `Armor::SOLID` is infinite, resistance 1, ricochets.

At a contact, in this order:

1. **Ricochet.** `sin(graze) = -dot(v, n) / |v|`. At or below `ricochet_angle_deg`, on a surface that
   ricochets, with ricochets left: `v' = (v - n vn)(1 - ricochet_friction) - n vn ricochet_restitution`.
2. **Penetration.** The line-of-sight thickness of a plate hit at obliquity `theta` is
   `thickness_m / cos(theta)`; times `resistance` it is `t_eff`. The ballistic limit is
   `v_bl^2 = ref_speed_m_s^2 * t_eff / penetration_m` (the thickness a shot defeats grows with its
   kinetic energy). A faster shot passes through at `sqrt(v^2 - v_bl^2)`, direction unchanged, and
   continues from its exit point `point + dir * (thickness_m + 2 radius_m) / cos(theta)`.
3. Otherwise the plain contact of `projectile::step`: bounce, rest or end.

At most one ricochet or penetration per projectile per tick (the contact ends the tick's travel, as a
bounce does). Each is reported as a `ContactEvent { slot, kind, point, normal, target, speed_in,
speed_out, exit, velocity_out, age_ticks }` for damage, decals and sound.

<!-- ignore-reason: regia_detsim is not a dependency of the book snippet crate; the unit tests of regia_detsim::projectile::armor run the same calls -->
```rust,ignore
use regia_detsim::projectile::{self, Armor, ArmoredScan, HitBox, PenetrationParams, ProjectileParams};

let rifle = PenetrationParams {
    penetration_m: 0.02,       // 2 cm of reference plate at 300 m/s
    ref_speed_m_s: 300.0,
    ricochet_angle_deg: 20.0,  // glances off at 20 degrees or less
    ricochet_restitution: 0.5,
    ricochet_friction: 0.1,
    max_ricochets: 2,
};
rifle.validate()?; // once, when the kind is loaded
let mut world = ArmoredScan::default();
world.shapes.boxes.push(HitBox { min: [10.0, -5.0, -5.0], max: [10.01, 5.0, 5.0] });
world.box_armor.push(Some(Armor::plate(0.01))); // a 1 cm sheet
// each tick:
let out = projectile::step_armored(&kind, &rifle, &physics, wind, &mut state, dt, &mut world);
if let Some(event) = out.event { apply_damage(event.target, event.speed_in, event.speed_out); }
if let Some(impact) = out.impact { end_shot(impact); }
```

Hosts with their own geometry implement `ArmoredHits` (the hit and its armor), wrap a `SegmentHits` in
`ArmorFn { hits, armor: |hit| ... }` to look the armor up from the hit, or in `Solid(hits)` (every
surface solid; ricochets still apply). `ProjectilePool::step_all_armored` steps a pool with a rules
lookup per slot (`None`: the plain contact) and appends impacts and events in slot order.

Give armor to shapes with a back face (a box plate, a hull). A plane is a half-space: a shot that
penetrates one starts the next tick inside it and meets it again.

### `detsim.projectile_penetrate`

Stateless. The parameters of `detsim.projectile_simulate` (among them `rate_hz`, default 60, and
`sample_every`, default 1) plus:

- `rules`: the `PenetrationParams` fields (missing: none).
- `geometry.planes[i].armor`, `geometry.boxes[i].armor`, `geometry.spheres[i].armor`:
  `{ thickness_m, resistance (default 1), ricochet (default true) }`; absent is solid.

The answer is `detsim.projectile_simulate`'s (`ticks`, `dt`, `alive`, `travelled_m`, `samples`,
`impact`) plus `events: [{ tick, kind: "ricochet" | "penetration", point, normal, target, speed_in,
speed_out, exit, velocity_out }]`. A tick with an event is always sampled.

```json
{ "method": "detsim.projectile_penetrate", "params": {
  "params": { "gravity_scale": 0.0, "drag_per_m": 0.0 },
  "rules": { "penetration_m": 0.02, "ref_speed_m_s": 300.0, "ricochet_angle_deg": 20.0 },
  "launch": { "vel": [300.0, 0.0, 0.0] },
  "geometry": { "boxes": [ { "min": [10.0, -5.0, -5.0], "max": [10.01, 5.0, 5.0], "armor": { "thickness_m": 0.01 } } ] },
  "steps": 60 } }
```

Errors (`data.code`):

| Code | When |
|---|---|
| `bad_params` | A field is missing, has the wrong type or is out of range; `data.field` names it (`rules.ricochet_angle_deg`, `geometry.boxes.armor.thickness_m`) and `data.kind` gives `not_finite`, `negative` or `out_of_range` for a validated number. |
| `steps_limit` | `steps` is 0 or above 36000, or the samples would pass 4096. |

## Hover hull contact

`HoverFleet::step_all` leaves hulls free to overlap. Call `HoverFleet::resolve_contacts(&setup,
&mut contacts)` right after it, every tick:

- `HullContactSetup::colliders`: one `HullCollider { half_height_m, mass_kg }` per hull type (by the
  type's index; past the end reads the last, empty reads `HullCollider::DEFAULT`, 0.75 m and 1000 kg).
- `HullContactSetup::obstacles`: static boxes (`ground_vehicle::dynamic::StaticBox`, the ground
  vehicles' obstacle type).
- `HullContactSetup::config`: `HullContactConfig { iterations (1 to 8), restitution (0 to 1), friction
  (0 to 3), push_fraction (above 0, at most 1) }`, default 2, 0.3, 0.3, 0.8.

Each hull is an oriented box in XZ, its `FleetHull` footprint (`half_length` along the nose,
`half_width` across), `pos[1] ± half_height_m` tall: a hull hopping over another does not touch it.
The contact is the dynamic ground vehicles' (ADR-10567), the same box test: separating axes for the
normal and the depth, the incident box's deepest vertex for the point, an impulse with restitution and
Coulomb friction over the masses and the yaw inertia of a uniform box, then a push out of the overlap
split by inverse mass. Only `velocity[0]`, `velocity[2]`, `yaw_rate` and the XZ position change; the
hover step answers them next tick. Pairs `(i, j)`, `i < j`, in slot order, then obstacles in slice
order, `iterations` times. Each contact is a `HullContact { pass, hull, other, depth, normal, point,
impulse, closing_m_s }`; `HoverFleet::hull_overlap` reads a pair's overlap for tests and debug views.

Rust error codes (`HullContactError::code`): `bad_config` (a `HullContactConfig` field), `bad_collider`
(a `HullCollider` field). Nothing changes on an error.

### `detsim.hover_fleet_collide`

Stateless: up to 32 hulls on a flat floor for up to 10000 ticks at 60 Hz.

- `hulls` (required): `[{ pos: [x, z], yaw, type, input: [throttle, strafe, steer] }]`; the input is
  held every tick.
- `hull_types`: up to 8 `{ half_length, half_width, half_height_m, mass_kg, params }`, `params` being
  `HoverParams` fields over the default hull.
- `contact`: the `HullContactConfig` fields, or `false` to run without the contact pass (a control).
- `obstacles`: up to 64 `{ center: [x, z], yaw, half_length_m, half_width_m, y_min, y_max }`.
- `floor_y`, `steps` (default 60).

The answer: `{ steps, dt, contact, hulls: [{ slot, pos, velocity, yaw, yaw_rate }], contacts: { count,
first_tick, list }, max_overlap_m, digest }`. `list` holds the first 256 contacts with their tick;
`max_overlap_m` is the deepest pair overlap left after any tick; `digest` is FNV-1a over every hull's
position, velocity, yaw and yaw-rate bits (two calls with the same parameters answer the same digest).

```json
{ "method": "detsim.hover_fleet_collide", "params": {
  "hulls": [ { "pos": [-30.0, 0.0], "yaw": 1.5707964, "input": [1.0, 0.0, 0.0] },
             { "pos": [0.0, -30.0], "input": [1.0, 0.0, 0.0] } ],
  "steps": 600 } }
```

Errors (`data.code`):

| Code | When |
|---|---|
| `hover_bad_params` | A hull type, contact setting or obstacle is wrong; `data.field` names it and `data.reason` is `bad_config`, `bad_collider`, `bad_obstacle`, `too_many`, `unknown_field`, `wrong_type`, `out_of_range` or a hover parameter code. |
| `hover_bad_input` | A position, yaw or input is not finite numbers of the right shape. |
| `hover_steps_limit` | `steps` is 0 or above 10000. |

## Limits

- Penetration does not deflect the shot, and a ricochet does not depend on the speed or the
  material beyond `Armor::ricochet`. No fragments or spall.
- A plate's thickness is the host's number, not measured from the shape.
- Hull contact has no swept test: two hulls closing faster than a hull length per tick can pass
  through each other (about 240 m/s for a 4 m hull at 60 Hz). It is `O(n^2)` in the hulls (a far
  pair costs a bounding-circle test): on a Steam Deck the pass added about 0.007 ms a tick for 32
  hulls, 0.06 ms for 100 and 5.7 ms for 900 (`examples/hover_fleet_cost.rs`,
  `sampler=rolling_field_contacts`).
