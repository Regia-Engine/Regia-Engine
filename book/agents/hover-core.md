# Hover controller core

`regia_phys_core::hover::step_hover(state, input, ground, params, rules)` runs a typed hover
controller over the shared `FloorQuery` surface. `HoverRules::AxisSpringLaw` uses core-owned
`HoverState`, `HoverInput` and `HoverParams`. `HoverRules::DetsimLaw` uses the existing
`regia_detsim::hover::HoverState`, input `[throttle, strafe, steer]` and
`regia_detsim::hover::integrator::CoreHoverParams`; it retains that law's arithmetic and ownership
of velocity, attitude and altitude. Its host continues integrating position.

This is a host-owned simulation API. The observation surface is the returned `HoverOutcome`
(contact closing speeds and `NonFinite` diagnostic), `StateHash::state_hash()`, and the raw
`DetState` snapshot. An agent driving a host reads those values through that host's existing
simulation state surface. No new editor protocol method is introduced.

## Axis-spring step

Create `HoverState::new(HoverClass::default())`, place `state.pose.position` at the wanted world
location, and pass the same fixed `HoverParams` every tick. Defaults are neutral engine values:
one metre clearance, a slow generic drive, no jump acceleration or leans, and no forward ground
lookahead. Games pass their own class and law settings. `class_override` supplies effective class settings while preserving the stored class block.
Every multiplier, threshold and switch is
a parameter; switch values at least 0.5 enable their documented branch.

`HoverGround` extends `FloorQuery`. Its default sample derives a gradient from the floor normal.
Override `hover_sample` to provide the exact original gradient, ride-damper gradient, footprint
attitude gradient, floor rise speed and moving-floor gradient. Override `hover_after_motion` for
support carry across a ledge and `hover_bounds` for world bounds. `LayeredGround` implements these
hooks using its existing floor, ride and post-motion queries. A missing floor is free fall.

Both laws share the fixed-order `spring_accel` primitive; its optional bias preserves each law's
addition order. The step applies body-axis acceleration, drag and friction; spring and jump-jet lift; yaw;
semi-implicit position; `TerrainWallParams` wall sliding; floor contact; and damped hull attitude.
Contacts report closing speed. The host decides damage and solver-body obstacle response.
The controller does not directly apply impulses to solver bodies.

## Vector-thrust step

`HoverRules::VectorThrustLaw` steps a `VectorHoverState` with `VectorHoverParams`. It reads the same
`HoverInput`, `HoverClass` and `HoverGround` and differs from the axis-spring law in these ways:

- One acceleration limit applies to the whole velocity error. A diagonal command does not accelerate
  faster than a straight one. The limit moves from `accel_thrust` to `accel_brake` as the error turns
  against the motion.
- Lift acts along the floor normal, blended with a normal sampled ahead of the motion. `lift_max` bounds it.
- `accel_drag_full` is the drag deceleration at `veloc_forward`; it grows with the square of the speed.
- Thrust follows the 3D hull axes, and the hull attitude is a quaternion that turns by limited angular
  accelerations (`alpha_track` for pitch and roll, `alpha_steer` and `alpha_damp` for yaw).
- A held jump accelerates by `accel_jump` along the hull's up axis at any height.
- An unpowered body ignores input and rests at `idle_clearance` of its altitude.
- A tick runs `substeps` equal parts, and each part evaluates the forces again.

`VectorHoverState::neutral_class()` is `HoverClass::default()` with an `alpha_track` of 8; with 0 the hull
never pitches or rolls. The law ignores `turbo`, `manual` and `player`. It moves the origin only: hull
contact comes from the solver through `HoverSeamDriver`. `HoverOutcome::hit.terrain` reports the closing
speed removed at the lowest clearance. The rustdoc of `VectorHoverParams` lists the formulas in order.

Run it with `law: "vector_thrust"` in `detsim.hover_layered`. Check it with
`cargo test -p regia_phys_core --test hover_vector`.

## Game laws and typed ground

`HoverRules::Game(tag)` names a law that a game owns. A game has two ways to provide one:

- Implement `HoverIntegrator` when the law reads the ground through `HoverGround`. Set
  `LAW = HoverRules::Game(tag)` and step it with `step_hover`.
- Implement `HoverIntegratorOn<G>` when the law needs its own ground type `G`. Set `RULES`, return
  the mode from `step_mode` and step it with `step_hover_on`. Every `HoverIntegrator` already
  implements this trait for each `G: HoverGround`.

A call whose rule does not equal the law's own rule returns `hover_law_mismatch` before any state
changes. Give each law its own tag value.

`HoverSeamDriver<S, G>` drives any such law through the solver seam. The state type implements
`HoverSeamBody`, which reads and writes the body pose and velocity. `AxisHoverSeamDriver` is the same
driver with the built-in `HoverState`; `with_rules` selects the rule.

## Edge policies

`HoverParams::policy` holds three opt-in rules. The defaults are the engine's own behavior, and
default settings keep their saved bytes and hashes. A build that does not know a rule refuses the
saved settings.

| Field | Default | Other choice |
|---|---|---|
| `zero_tie` | `Positive`: a zero from the forward drag cap is `+0.0` | `SecondOperand`: a tie of two zeros keeps the sign of the forward speed |
| `class_range` | `NonNegative`: a negative speed limit or acceleration is `hover_bad_params` | `AnyFinite`: any finite number runs through the same formulas; the rest altitude must stay above zero |
| `non_finite` | `Recover`: poisoned rates and attitudes become zero, and a non-finite new position keeps the old pose | `PassThrough`: rates, attitudes and the new pose are stored as computed |

`zero_tie` can change only the sign of a zero. With either `non_finite` choice, a non-finite start
position is refused, non-finite velocity components become zero and the outcome reports it.
`detsim.hover_layered` takes the three rules as parameters (see [Hover on layered trimesh](hover-layered.md)).
Check them with `cargo test -p regia_phys_core --test hover_policy`.

## Saved state and checks

Save and hash law settings alongside controller state. Both `HoverParams` and `CoreHoverParams`
implement `DetState` and `StateHash`; the typed integrator requires those traits for its settings.

The full `HoverState` snapshot includes the world pose, class settings, velocity, yaw/tilt rates,
last pilot axes, turbo and jump latches, minimum burn, thrown state and the reserved crouch flag.
`save_motion` writes the standalone 129-byte motion block; the full state prefixes the 48-byte
basis pose. Floats preserve raw bits, including signed zero. `StateHash` includes every saved field.
Ground-query scratch and external query references are not saved.

For a deterministic check, step Strict and Fast from identical saved bytes and compare snapshots
after every tick. Restore a mid-run snapshot and continue with the same input stream. Use
`cargo test -p regia_phys_core --test hover_integrator` for the rest, freeze, jump, continuation,
mode and refusal contracts; `oracle_partner_hover` and `oracle_partner_hover_step` compare reference
expressions by raw state bits. The typed deterministic-law comparisons are
`cargo test -p regia_detsim --test hover_core_integrator`.

| Code or diagnostic | Meaning | State effect |
|---|---|---|
| `hover_law_mismatch` | The selected rule does not belong to the typed state | Refused before mutation |
| `hover_bad_params` | Non-finite settings, an unusable divisor or invalid wall work bounds | Refused before mutation |
| `NonFinite` | A poisoned pose or non-finite computed motion | Invalid input position is left unchanged; non-finite velocity components are reset and reported |

Errors use lowercase ASCII and underscores. `NonFinite` is a typed diagnostic, not a protocol
error code. No process-global log latch affects a later tick.
