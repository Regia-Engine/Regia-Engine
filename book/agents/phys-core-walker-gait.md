# Physics v2 Walker Gait (Agents)

`regia_phys_core::gait` implements a deterministic multi-legged walker gait on the physics core
(ADR-15581), complementing `regia_phys_core::character::CapsuleStep` (which is a single-capsule
character controller rather than a legged gait):

- **Gait patterns:** six-leg alternating tripod, ripple, metachronal wave, quadruped walk/trot/pace/bound,
  biped walk, custom `1..=16`-leg diagrams, and speed-switched `GaitPatternSet` transitions with
  hysteresis.
- **Per-leg placement on `FloorQuery` and `LayeredGround`:** `FloorQueryGround` wraps any `FloorQuery`
  (`NearestFloor`, `FloorUnder`, `RawGrid`, `RestFloor`) and `LayeredGaitGround` calls
  `LayeredGround::floor_under_with` directly across terrain, static bridges/ramps/tunnels, and
  optional obstacle bodies (`FloorBodyPolicy`). Each foot retains its surface kind, floor layer, and
  hit id.
- **Slopes and obstacle step-over:** checks vertical `ground_band`, surface normal slope and step slope
  against `max_slope`, vertical rise against `max_step_height`, 3-D hip reach against `max_reach`,
  overhead ceiling clearance against `min_headroom`, and an optional deterministic `FootholdHook`.
  Refused landings run a bounded 8-direction ring search (`foothold_candidates`, `foothold_spacing`)
  before holding lift-off or hanging. Chord probing (`obstacle_clearance`, `obstacle_probe_samples`)
  lifts swinging arcs cleanly over intermediate curbs and obstacles.
- **Body height and tilt from the feet:** weighted foot-floor height with exponential ease
  (`height_tau`) and slew cap (`height_slew`), centered 2×2 least-squares foot-plane pitch and roll
  with collinear fallback, optional locomotion lean (`pitch_thrust`, `pitch_aim`, `roll_strafe`), and
  selectable first-order exponential or second-order spring-damper attitude tracking.
- **Stomp and foot contacts through `DiscPushSolver` (`DiscRole::Foot`, ADR-14454):**
  `build_foot_discs` projects each leg into a `DiscBody` with `DiscRole::Foot` (carrying its floor
  layer and `!planted || airborne` state), `resolve_foot_contacts` runs `DiscPushSolver::step` and
  `DiscPushSolver::crush` against world targets, emits `StompContact` records for high-speed
  touchdowns, and `push_gait_disc_events` writes contacts and stomps into `TickEvents`
  (`DISC_FEATURE_FOOT_CONTACT`, `DISC_FEATURE_FOOT_STOMP`).
- **Lockstep determinism:** plain `f32` state, no `mul_add`, all transcendentals and square roots
  through `DetMath` (`PinnedLibm`, `PortableTrig`, or `LibmBare`), `DetState` snapshots and
  `StateHash` digests, bit-identical in `Mode::Strict` and `Mode::Fast` across `x86_64` and `aarch64`.

## Discovery

Read this guide through `agent.guide` with `topic: "phys-core-walker-gait"`.
`agent.schema` with `method: "physics.v2_walker_gait_simulate"` returns the parameter and heavy-call
contract; the method is included in the dispatcher coverage list.

## `physics.v2_walker_gait_simulate`

Stateless read-only method (`Permission::Read`, `Cost::Heavy`, tool `physics_v2_walker_gait_simulate`)
that runs `regia_phys_core::gait` headlessly and returns summary metrics, sampled telemetry trace
frames, and Strict `state_hash` and `events_hash` digests.

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `scenario` | string | no | `"flat_walk"` (default), `"slope_climb"`, `"obstacle_step"`, `"layered_bridge"`, `"stomp_contact"`, `"turn_in_place"`, or `"custom"`. |
| `pattern` | string | no | `"tripod"` (default), `"ripple"`, `"wave"`, `"auto"` (wave→ripple→tripod), `"quadruped_walk"`, `"trot"`, or `"biped_walk"`. |
| `math` | string | no | `"pinned_libm"` (default) or `"portable_trig"`. |
| `steps` | integer | no | Number of simulation steps (`1..=3600`, default `120`). |
| `dt` | number | no | Fixed timestep in seconds (`0.001..=0.1`, default `1/60`). |
| `trace_stride` | integer | no | Sample telemetry every `N` steps (`1..=60`, default `10`). Final frame is always included. |
| `inputs` | array | no | Per-step objects `{ forward, strafe, steer, aim, jump, turbo, crouch, performance }` when `scenario` is `"custom"` (at most `3600` items; last item repeats once exhausted). |
| `params` | object | no | Optional numeric overrides: `forward_speed`, `reverse_speed`, `strafe_speed`, `acceleration`, `step_length`, `clearance`, `swing_lift`, `max_slope`, `max_step_height`, `obstacle_clearance`, `attitude_weight`, `max_pitch`, `max_roll`, `stomp_min_speed`, `foot_radius`. |

### Example

```json
{
  "method": "physics.v2_walker_gait_simulate",
  "params": {
    "scenario": "stomp_contact",
    "pattern": "tripod",
    "math": "pinned_libm",
    "steps": 90,
    "trace_stride": 15
  }
}
```

### Result

Returns `{ scenario, pattern, math, steps, dt, state_hash, events_hash, summary, trace }`:

- `state_hash`: 16-hex-digit deterministic `StateHash` of `WalkerGaitState` at the final tick.
- `events_hash`: 16-hex-digit folded digest of all per-step `StepReport`s and `TickEvents` emitted
  during the run.
- `summary`: `{ start_pos, end_pos, distance_m, final_yaw_rad, min_body_y, max_body_y,
  peak_pitch_rad, peak_roll_rad, min_stability_margin, touchdowns, liftoffs, forced_steps,
  refused_footholds, replants, disc_pushes, stomp_contacts, settled }`.
- `trace`: sampled frames `{ step, t, pos, yaw, pitch, roll, planted_mask, stability_margin,
  layer, touchdowns, stomps }`.

### Refusals

All parameter and runtime errors return `F0002` with `data.reason`:

- `bad_params`: unknown `scenario`, `pattern`, `math`, unknown `params` override key, non-finite
  numeric input, `dt` outside `[0.001, 0.1]`, `steps == 0`, or `trace_stride` outside `1..=60`.
- `steps_limit`: `steps` or `inputs.len()` exceeds `3600`.
- `gait_error`: the gait parameter validation or stepper rejected the run (`gait_settings`,
  `gait_input`, `gait_state`, `gait_floor`, `gait_step_too_large`, or `gait_pattern`).

## Rust library usage and snapshots

```text
use regia_phys_core::gait::{
    FloorQueryGround, WalkerGaitParams, WalkerGaitStepper, WalkerInput,
};
use regia_phys_core::PinnedLibm;

let params = WalkerGaitParams::regia_hexapod();
let stepper = WalkerGaitStepper::strict(PinnedLibm);
let ground = FloorQueryGround::new(&layered_ground);
let mut state = stepper.at_rest(&params, [0.0, params.clearance, 0.0], 0.0, &ground)?;
let report = stepper.step(&params, &mut state, WalkerInput { forward: 1.0, ..Default::default() }, 1.0 / 60.0, &ground)?;
```

- `WalkerGaitParams`, `WalkerGaitState`, `WalkerMotionParams`, `GaitPosture`, `GaitPattern`,
  `GaitPatternSet`, and `FootContactParams` all implement `DetState` and `StateHash`.
- Library error codes (`GaitError::code`): `gait_settings`, `gait_input`, `gait_state`,
  `gait_floor`, `gait_step_too_large`, `gait_pattern`. Every refused call leaves `WalkerGaitState`
  untouched.
- A `WalkerGaitParams` holding a `FootholdHook` records the hook presence bit in its snapshot and
  refuses plain `DetState::load`; reattach hooks after restoring parameters.

## Tests

- `cargo test -p regia_phys_core --test walker_gait`: tripod cruise, slope height/tilt, spring
  attitude and lean, curb obstacle clearance with control, steep cliffs and voids, `LayeredGround`
  bridge/tunnel isolation and body obstacles, `DiscPushSolver` `DiscRole::Foot` pushes/stomps/crushes,
  driven mode and teleport replants, idle settle and turn-in-place, pattern switching, jumps,
  `FootholdHook`, snapshot round-trip and hostile decode, atomic validation, and multi-provider
  Strict == Fast checks.
- `cargo test -p regia_phys_core --test walker_gait_golden -- --nocapture`: four locked cross-arch
  `Mode::Strict` == `Mode::Fast` goldens printing `PLATFORM LEGS:` digests.
- `cargo test -p regia_agent_sim --lib phys_core_walker_gait`: agent method schema, contract, all
  scenarios, determinism, and refusals.
