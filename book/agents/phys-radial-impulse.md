# Radial impulses and forces (`regia_phys_core::radial`)

`regia_phys_core::radial` is the deterministic explosion push of physics v2 (ADR-14256): a center, an
inner radius and a falloff band, and a push for every body or shape inside it. Every constant is a field
of `RadialParams`, every rule choice is an enum with a hook arm, and an escape hook can replace or drop any
single push. It is Strict-safe: f32 only, no fused multiply-add, no transcendental (only `+ - * /`,
comparisons and the IEEE square root), and a fixed visiting order, so the same blast gives the same bits
on every supported target and at any worker count.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; tests/radial_impulse.rs runs the same calls against a brute-force world -->
```rust,ignore
use regia_phys_core::linalg::Vec3;
use regia_phys_core::radial::{explode, NoHooks, RadialParams, Strength};

// A 4 m blast, full strength to 2 m, linear to zero at 4 m, 50 N·s at the center of mass.
let params = RadialParams::new(Vec3::new(0.0, 1.0, 0.0), 2.0, 2.0, Strength::Impulse(50.0));
let outcome = explode(&mut world, &NoHooks, &params)?; // world: impl RadialWorld
for hit in &outcome.pushed {
    // ascending body id, then shape id: (body, shape, impulse, point)
}
for hit in &outcome.controllers {
    // controller bodies are reported, never pushed: the controller decides what a push does
}
```

## World access

The core reads and writes the world only through four small traits; `RadialWorld` is all four.

| Trait | Methods | Used for |
|---|---|---|
| `RadialBodies` | `kind`, `center_of_mass`, `mass`, `apply_impulse_at_point(body, impulse, point, wake)` | Body kind (dynamic, controller, kinematic, static), the center-of-mass point, `PerMass` strength, the external-impulse path |
| `RadialOverlap` | `overlap_sphere(center, radius, mask, out)` | The candidate shapes; any order, duplicates allowed |
| `RadialClosestPoint` | `closest_point`, `centroid`, `projected_area`, `shape_scale` (default `1`) | The closest-point application, `PerArea` strength, the per-shape scale |
| `RadialRay` | `cast_ray(from, to, mask)` | `Occlusion::Ray` |

The wiring to the v2 world (its broadphase tree, shapes and external-impulse path) is not in this crate
yet; `tests/radial_impulse.rs` runs the core against a brute-force world that implements the four traits.

## Order

1. **Plan** (`RadialPlan::new`): validate, query the sphere `(center, outer, mask)`, drop candidates whose
   `layers & mask` is zero, sort by `(body, shape)` and dedup (the query's order never matters), drop
   static and kinematic bodies, mark controllers. One sample per shape (`ClosestPoint`) or per body
   (`CenterOfMass`).
2. **Evaluate** (`RadialPlan::evaluate_range`): each sample is a pure function of the plan, the world and
   the hooks. `Mode::Fast` may split the range over any number of workers; `Mode::Strict` runs one pass.
   The bits are the same either way.
3. **Apply** (`RadialPlan::apply`): one serial pass in ascending `(body, shape)` order. Dynamic bodies get
   `apply_impulse_at_point` (and wake when `wake` is set); controllers go to `RadialOutcome::controllers`.

`explode` runs between steps: the velocity changes before the next step's solve, through the same path
as any other external impulse. A `RadialField` blast (a force over several ticks) runs at the start of
each step and delivers `magnitude · dt` per tick.

## Per-sample math

`o = center - upward_bias · up`, `outer = radius + falloff_width`.

- Closest point: `(q, d) = closest_point(body, shape, center)`; skip on a zero shape scale or `d > outer`;
  the point is `q`, or the shape centroid when `d == 0`.
- Center of mass: `p = center_of_mass(body)`, `d = |p - center|`; skip when `d > outer`.
- Direction: `v = p - o`, `l2 = v.x·v.x + v.y·v.y + v.z·v.z` (left to right). When `l2 > min_direction_sq`,
  `n = (s·v.x, s·v.y, s·v.z)` with `s = 1 / sqrt(l2)` (the IEEE square root, then one division).
  `min_direction_sq` is the only floor: a tiny but nonzero offset above it is a unit vector. Otherwise
  `n = fallback_direction` as given (never normalized or scaled, so it may be zero). An exact zero
  offset takes the fallback even at `min_direction_sq = 0`; nothing divides by zero.
- Magnitude: `(((base · falloff) · occlusion) · shape_scale) · body_scale`, then `· dt` for a force tick.
- A sample whose impulse or point is not finite (a hook returned a NaN) is dropped.

| Rule | Arms |
|---|---|
| `Falloff` | `None` (1); `Linear` (`clamp((outer - d) / falloff_width, 0, 1)` past `radius`); `InverseSquare { reference }` (`min(reference² / d², 1)`); `Curve { knots }` (piecewise linear over `d / outer`, at most 64 knots, strictly ascending); `Hook(id)` |
| `ApplicationPoint` | `CenterOfMass` (no torque); `ClosestPoint` (per shape, adds torque) |
| `Strength` | `Impulse(k)`; `PerArea(k)` (times projected area); `PerMass(k)` (a velocity change). Negative pulls. |
| `Occlusion` | `None`; `Ray { mask, blocked_scale }` (a ray from the center; another body hit first scales by `blocked_scale`); `Hook(id)` |
| `BodyScale` | `One`; `Hook(id)` |

`RadialHooks` has a neutral default for every hook (`NoHooks`); `escape(id, sample)` returns `Keep`,
`Skip` or `Replace { impulse, point }`.

`RadialParams::box3d(position, radius, falloff, impulse_per_area, mask_bits)` is Box3D's
`b3World_Explode` as one member of the family (closest point, projected area, linear falloff, `(1, 0, 0)`
fallback). It works in world space where Box3D works in the shape's frame, so the last bits of a
direction can differ from Box3D's.

## Force blasts are saved state

`RadialField::start_force(params, ticks)` returns a blast id; `cancel(id)` stops it; `apply_tick(world,
hooks, dt)` pushes every live blast in ascending id and counts its ticks down. The field implements the
raw-bits state codec (`Snapshot`, tag `radfield`, version 1) and `StateHash`, so a restored field steps
exactly like the straight run. An instant `explode` keeps no state.

## Wire forms and errors

`RadialParams`, `RadialHit` and `RadialOutcome` derive serde (vectors as `[x, y, z]`, enums snake_case),
so a protocol method can take a blast and return its pushes as JSON:

```json
{"center": [0, 1, 0], "radius": 2, "falloff_width": 2, "falloff": "linear",
 "application": "center_of_mass", "strength": {"impulse": 50},
 "upward_bias": 0, "up": [0, 1, 0], "fallback_direction": [0, 1, 0],
 "min_direction_sq": 1.4210855e-12, "occlusion": "none", "body_scale": "one",
 "mask": 18446744073709551615, "wake": true, "escape": null}
```

`RadialError::code()` names the refused field: `non_finite_center`, `bad_radius`, `bad_falloff_width`,
`bad_reference`, `curve_empty`, `curve_too_long`, `curve_non_finite`, `curve_unsorted`,
`non_finite_strength`, `non_finite_bias`, `non_finite_fallback`, `bad_min_direction`,
`bad_blocked_scale`, `zero_ticks`, `bad_dt`, `field_full`, `ids_exhausted`.

The agent-protocol method (a `physics.radial_impulse` call on the running v2 world) and the event-stream
entry for each push arrive with the v2 world wiring.

## Tests

`cargo test -p regia_phys_core --test radial_impulse`: every falloff rule, the Box3D member, occlusion
(ray and hook), the escape hook, controllers and layers, the direction floor as the only floor, every
invalid parameter class refused with its code by `validate`, `explode`, a force plan and `start_force`,
the field's own refusals (`zero_ticks`, `bad_dt`, `field_full`, `ids_exhausted`), every field of a field
snapshot corrupted one at a time (refused with the code of what it broke, or free data such as a mask or
a hook id that round-trips to the changed value), every proper prefix of a snapshot body, each damaged
frame (magic, tag, version, kind, hash, truncated, trailing bytes, reader limits), the same `StateHash`
in Strict and Fast at 1, 2, 4, 8 and 16 workers, replay independent of insertion order, a force blast
restored from a snapshot, and the det golden `radial_det_golden`.

`RadialParams::box3d`, its constant `BOX3D_MIN_DIRECTION_SQ` and the closest-point rules of the module
are a port of Box3D's `b3World_Explode` (MIT); the file's header and `docs/ported-sources.toml` carry the
attribution, and the rest of the family is the engine's own design.
