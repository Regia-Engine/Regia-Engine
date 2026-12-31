# Lockstep walker

`regia_detsim::walker` is a walking and flying character for a lockstep simulation: one pure function
per fixed tick, the same bits on every OS and CPU architecture (ADR-8012 A-4, ADR-8510). It has the
rules of the framework character (`regia_framework::character`): walk, run, crouch, braking, air
control, the coyote and jump-buffer windows, extra jumps, ground snap, steps and slopes, moving ground.
It adds suit (jet) flight with a fuel tank, the low-g suit jump of `regia_detsim::lowg`, and the speed
of the last landing for a game's fall damage.

<!-- ignore-reason: regia_detsim is not a dependency of the book snippet crate; the module doctest of regia_detsim::walker runs this loop -->
```rust,ignore
use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::walker::{self, FlatMover, WalkerInput, WalkerParams, WalkerState};

let params = WalkerParams::default().sanitized(); // or a game's own, validated at load
let world = WorldPhysics::EARTH;                   // a match setting: every peer uses the same one
let mover = FlatMover::new(0.0);                   // or HeightfieldMover, or the world geometry
let mut state = WalkerState::standing(&params, [0.0, 0.0]);
// Each tick, for every walker in a fixed order, with the tick's input from the command stream:
let input = WalkerInput { move_z: -1.0, jump_pressed: true, ..WalkerInput::default() };
let report = walker::step(&params, &world, &mover, &mut state, &input, 1.0 / 60.0);
if report.landed && state.landed_speed > 12.0 {
    // fall damage
}
```

The step owns the whole state (`WalkerState`: position, velocity, yaw, ground, crouch, jump timers,
fuel, landing speed, mode); collision is the mover's. Hash and snapshot every `WalkerState` word
(`walker::hash_walker` feeds them to the golden harness's hasher).

| Item | What it is |
|---|---|
| `step(params, world, mover, state, input, dt) -> WalkerReport` | One tick. The report says `jumped`, `landed`, `thrusting`, `ceiling_hit`, `recovered` (a poisoned state was reset) and `skipped` (a bad `dt`). |
| `WalkerParams` | The settings, field for field the framework's `CharacterMovement` (table below), plus `jump: JumpRule`, `facing: Facing` and `suit: Option<SuitFlight>`. `WalkerParams::DEFAULT` is the framework's defaults. |
| `JumpRule::Velocity(v)` | A fixed launch speed (m/s) under the world's gravity. |
| `JumpRule::Apex { earth_apex_m }` | The suit jump: launch speed `lowg::jump_velocity` on the world's gravity and low-g mode; the arc flies under `hover::jump_gravity`, so mode A (`LowG::Governor`) keeps the Earth apex on every world and mode B (`LowG::Physical`) flies the true arc (`lowg::arc_row_for` gives the same apex). |
| `SuitFlight { thrust_m_s2, max_climb_m_s, fuel_s, recharge_s, atmosphere_driven }` | Thrust while `fly_held` and fuel is left, climb capped at `max_climb_m_s`; the tank refills on the ground in `recharge_s`. With `atmosphere_driven` the thrust is scaled by `lowg::air_thrust_scale` of the world's air (zero in vacuum); otherwise it is the same everywhere (a rocket). `SuitFlight::ROCKET` is a starting point. |
| `WalkerInput { move_x, move_z, yaw, sprint, crouch, jump_pressed, fly_held }` | One tick's input: a world-space stick (clamped to length 1), the controller yaw (read with `Facing::Controller`), and the buttons. `jump_pressed` is the press edge. |
| `WalkerMode` | `Walking`, `Falling` (a jump, a fall, a slide down ground too steep to stand on) or `Flying` (under thrust this tick). |
| `DetMover` | The collision seam: `move_capsule(pos, radius, half_height, delta, max_slope, step_height, snap) -> MoveOutcome { pos, grounded, ground_normal, ground_velocity, ceiling_hit }` and `has_headroom(pos, radius, half_height, rise)`. |
| `FlatMover { ground_y, ceiling_y }` | An endless floor, with an optional flat ceiling. |
| `HeightfieldMover::new(h)` | Ground from a height function `h(x, z)`: the framework's `HeightFieldQuery` rules, with a step edge read as flat ground (per axis, the gentler one-sided slope) and a slide down ground steeper than `max_slope`. |
| `regia_world_geom::walker_mover::GeomMover` | W-30's capsule mover in height bands over a cooked world geometry (feature `stage_b`): walls, steps, ledges, roofs, stick-down; the walker's vertical move lands on its floors and stops under its ceilings. |
| `WalkerMix` | The golden scenario `walker_mix`. |
| `WalkerRateModel` | The walker as a rate-gate model (`golden::rate_gate::measure`). |

## The framework character on the walker

A lockstep game keeps the framework's character API: add `character::lockstep::LockstepWalker`
(the walker state, the match's `WorldPhysics`, an optional `JumpRule` and `SuitFlight`) and
`CharacterSteppedExternally` to the character, and call
`character::lockstep::step_character_lockstep(world, mover, entity, &input, dt)` from the lockstep
tick. It runs `walker::step` on the component's state with `walker_params(&movement, &walker)` and
writes the `Transform` (position, yaw), `CharacterState` and `CharacterMovement::mode` back, so
animation, cameras and `physics.characters` keep working; the walker state is the sim's.
`walker_input(&character_input, yaw, fly_held)` builds the input.

| `CharacterMovement` | `WalkerParams` |
|---|---|
| `radius`, `half_height`, `max_walk_speed`, `sprint_speed_multiplier`, `acceleration`, `braking_deceleration`, `air_control`, `max_jumps`, `coyote_time`, `jump_buffer_time`, `gravity_scale`, `max_slope_angle`, `step_height`, `crouch_half_height`, `crouch_speed_multiplier`, `turn_rate` | the same field |
| `jump_velocity` | `jump: JumpRule::Velocity(jump_velocity)`, unless `LockstepWalker::jump` is set |
| `snap_to_ground_distance` | `snap_to_ground` |
| `rotation_mode`: `OrientToMovement`, `UseControllerYaw` | `facing`: `Movement`, `Controller` |
| `ground_friction`, `mass` | none: the step does not read friction; mass weighs only rapier pushes |
| `mode` | state (`WalkerState::mode`); `Swimming` and the custom modes are not modelled |
| (the framework's `GRAVITY`, 9.81) | `WorldPhysics::gravity_m_s2` (9.81 in `WorldPhysics::EARTH`) |
| (the framework's cheat `Flying`: no gravity, velocity follows the stick) | none; the walker's `Flying` is suit thrust |

The two paths share their rules, not their bits: the walker's arithmetic is the lockstep kit's
(`regia_detsim::math`, `det_*`, arrays), the native path's is glam's. On flat ground they agree within
1 mm over four seconds of walking, running, a jump and a crouch
(`native_and_lockstep_paths_agree_on_flat_ground`), and the lockstep path is `walker::step` bit for bit
(`framework_lockstep_path_matches_walker_step`). Root motion, traversal moves and ragdolls stay on the
native path.

## Bad input

| Bad value | What the step does |
|---|---|
| `dt` NaN, infinite, 0 or negative | Nothing (`skipped`). |
| An input axis NaN or infinite | Reads 0; a NaN or infinite yaw reads the current yaw. |
| A NaN or infinite word in the state | Resets to rest first (`recovered`): velocities and timers zero, the position kept if finite (the origin otherwise), a full tank. |
| A move that comes out non-finite (absurd but finite settings) | Keeps the previous position and stops the walker. |

The step does not validate its settings. `WalkerParams::validate()` returns the first bad field in
declaration order as a `WalkerParamsError` (`field`, `kind`, `bits`); each field's range is in its doc
comment. `sanitized()` gives a NaN or infinite field the default, clamps an out-of-range one to the
nearer bound, and keeps a valid set bit for bit.

| Code | Meaning |
|---|---|
| `not_finite` | The field is NaN or infinite. |
| `negative_zero` | `-0.0` where the range starts at 0. |
| `out_of_range` | Outside the field's range, or `crouch_half_height` above `half_height`. |

## Agent protocol

`detsim.walker_simulate` steps a walker on a flat floor and is stateless (it changes nothing):

```json
{"method":"detsim.walker_simulate","params":{
  "steps": 240,
  "params": {"jump_apex_m": 2.25, "max_jumps": 2, "suit": {"atmosphere_driven": true}},
  "world": {"gravity_m_s2": 1.62, "air_density_kg_m3": 0.0, "vacuum": true, "low_g": "governor"},
  "inputs": [{"move_z": -1.0, "ticks": 60}, {"move_z": -1.0, "jump": true, "ticks": 90}, {"fly": true, "ticks": 30}]
}}
```

`params` takes any `WalkerParams` field by name (`jump_velocity` or `jump_apex_m`, `facing`
`"movement"` or `"controller"`, `suit` as an object); omitted fields keep the default. `world` takes
the `WorldPhysics` fields (`low_g` `"governor"` or `"physical"`; default Earth). Each input entry is
held for `ticks` ticks (a jump presses on the first); after the list the walker idles. `rate_hz`
(default 60), `floor_y` (default 0) and `start` (the capsule centre; default standing at the origin)
are optional. The reply is `{ steps, rate_hz, final: { pos, vel, yaw, grounded, ground_normal,
crouched, jumps_used, coyote_left, buffer_left, fuel_left, landed_speed, jumping, mode }, jumps,
thrust_ticks, landings: [{ tick, speed }], landing_count, max_height, hash }`; `hash` is the golden
harness's run hash over every tick's state, so two hosts that answer the same `hash` stepped the same
bits.

| Error code | Meaning |
|---|---|
| `walker_bad_steps` | `steps` missing or not 1 to 100000, or `rate_hz` not 1 to 1000. |
| `walker_bad_params` | An unknown or invalid `params` field (the message carries the `WalkerParams::validate` code), both jump rules, or a bad `start`. |
| `walker_bad_world` | An unknown or invalid `world` field (`WorldPhysics::validate`), or a bad `floor_y`. |
| `walker_bad_inputs` | `inputs` not an array of at most 4096 objects, an unknown field, a non-number axis or a bad `ticks`. |

`physics.characters` reports `lockstep: true` for a character on the walker, with the walker's
`fuel_left` and `landed_speed` (both null on the native path).

## Check it

```sh
cargo test -p regia_detsim --lib walker::tests
cargo test -p regia_detsim --test det_golden -- --nocapture
cargo test -p regia_framework --lib character::lockstep
cargo test -p regia_world_geom --features stage_b,fixtures --test walker_mover
cargo test -p regia_agent_sim --lib detsim_walker character_physics
```

`coyote_and_buffer_windows_fire_on_their_ticks` pins the windows in ticks at 60 and 120 Hz (coyote
0.15 s: 9 and 17 ticks; buffer 0.15 s: the press ticks before landing that still fire) and runs the
60 Hz vs 120 Hz rate gates on the walker. `stairs_and_slopes_via_the_mover` climbs a 0.3 m step, stops
at a 0.6 m one (step height 0.35 m) and slides down a 50° slope with a 45° limit.
`suit_flight_has_no_thrust_in_vacuum_when_atmosphere_driven`, `fuel_runs_out_and_recharges_on_ground`,
`landing_speed_reports_the_impact` (a 10 m drop lands within 1 % of `sqrt(2 g h)`) and
`walker_ignores_nan_input` cover the rest. The golden `walker_mix` (600 ticks of seeded input for an
Earth walker with a rocket suit and two low-g walkers, mode A and mode B, on a procedural field of
swells and terraces) is in `crates/regia_detsim/goldens/walker_mix.detgold` with a hash per target
([Determinism goldens](det-golden.md)).

For configurable kick/drift ordering, size/slope rules, posture clearance and layered-floor impact
probes, pass the optional `family` object described in [Character family](character-family.md).
Omitting it retains this page's existing walker and bit contract.

When `family` selects the configurable physics-core model, its stable errors are
`character_bad_dt`, `character_bad_input`, `character_bad_params`, `character_bad_result` and
`character_bad_state`. See [Character family](character-family.md) for their meanings and the
family settings, floor planes and landing reports. Omitting `family` keeps the existing walker errors.
