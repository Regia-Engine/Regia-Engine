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
