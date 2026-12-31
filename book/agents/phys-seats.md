# Deterministic vehicle seats (`regia_phys_core::seats`)

`regia_phys_core::seats` implements deterministic lockstep vehicle seats, troop-carrier boarding and
unloading, and pilot ejection with launch velocity, flight and landing (ADR-15582). It builds
directly on two core modules:

- **`regia_phys_core::mount` (ADR-14257):** every seat anchor is placed on the carrier with
  `mount::compose(carrier_pose, seat.local_frame)` (exact scalar `f32` operation order, no
  renormalization). Gunner and turret stations attach a `MountSettings` whose parent poses are
  `compose(carrier.before, seat.local_frame)` and `compose(carrier.after, seat.local_frame)`.
- **`regia_phys_core::modes` (ADR-14258):** boarding, controlled leaving and manual ejection each
  carry a `ModeGate` evaluated against the carrier's `ModeReport`. `AutoUnloadRule` automatically
  disembarks matching seats when the mode machine enters or settles in a deploy state (such as a
  troop carrier opening its rear ramp). `hatch_mode_def` builds a ready-to-compile two-state
  `MachineDef` (`HATCH_STATE_CLOSED = 0`, `HATCH_STATE_OPEN = 1`).

Every threshold, offset, velocity rule, drag law, fall-damage formula and carrier-destruction policy
is a parameter, enum or hook. One `DetMath` provider produces identical bits in `Mode::Strict` and
`Mode::Fast` across x86_64 and aarch64.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; the module doctest runs the same calls -->
```rust,ignore
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::mount::NoHooks as NoMountHooks;
use regia_phys_core::seats::{
    CarrierId, CarrierPose, CarrierSeatConfig, FlatFloorWorld, NoSeatHooks, OccupantId,
    SeatCarrier, SeatCommand, SeatStepInput,
};
use regia_phys_core::{Mode, PinnedLibm};

let mut carrier = SeatCarrier::new(CarrierId(1), CarrierSeatConfig::troop_carrier(4))?;
let world = FlatFloorWorld::at(0.0);
let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 1.0, 0.0), Default::default()));
let cmds = [SeatCommand::Board {
    occupant: OccupantId(7),
    team: 1,
    role_bits: u32::MAX,
    mass: 80.0,
    position: Vec3::new(0.0, 0.0, 1.0),
    preferred_seat: None,
    preferred_role: None,
    allow_displace: false,
}];
let mut events = Vec::new();
let _fp = Mode::Strict.enter_step();
let input = SeatStepInput {
    pose,
    commands: &cmds,
    seat_aims: &[],
    eject_inputs: &[],
    mode_report: None,
    mode_events: &[],
    dt: 1.0 / 60.0,
};
let report = carrier.step(
    &PinnedLibm,
    &world,
    &mut NoSeatHooks,
    &mut NoMountHooks,
    &input,
    &mut events,
)?;
```

## One tick, in order

`SeatCarrier::step` validates all inputs upfront (a refused step leaves `SeatCarrierState` and the
caller's event buffer unchanged), then executes seven deterministic stages:

1. **Tick advance.** `tick ← tick.saturating_add(1)`. Sample `carrier_pose` from `pose.before` or
   `pose.after` by `config.pose_sample`. Record `existing_ejectees = state.ejectees.len()` so
   occupants launched on this tick retain their exact launch pose and launch velocity at tick end
   and begin flight integration on the next tick.
2. **Timed seat transitions.** In ascending seat index order (`0..seats.len()`), decrement
   `Boarding` and `Leaving` counters (skipped if `destroyed`). At `remaining_ticks <= 1`, complete
   boarding (`SeatEvent::Boarded`) or controlled leaving (`SeatEvent::Left`; if candidate exits are
   all blocked, emit `ExitBlocked` and keep the occupant seated).
3. **Mode-machine auto-unload.** When `!destroyed` and `config.auto_unload` matches `mode_events`
   (`AutoUnloadTrigger::OnEnterEvent`) or `mode_report` (`AutoUnloadTrigger::WhileSettled`),
   disembark all matching `Seated` slots in ascending seat index order as one formation batch.
4. **Commands.** Execute `input.commands` in slice order: `Board`, `Leave`, `SwitchSeat`,
   `EjectOccupant`, `EjectSeat`, `EjectAll`, `UnloadAll`, `KillOccupant`, `DestroyCarrier`,
   `SetSeatEnabled`, `ClearLandedEjectees`.
5. **Seat world poses & articulated mounts.** For each seat `0..seats.len()`, compute
   `anchor = compose(sampled, seat.local_frame)` and step any attached `MountSettings` (ADR-14257).
6. **Airborne ejectee flight & landing.** For each ejectee in `0..existing_ejectees` still
   `Airborne`, call `step_ejectee` in ascending ejection order (gravity, drag, rise-gated air
   control, position integration, roof sweep, `FloorQuery` landing and fall damage) and emit
   `SeatEvent::Landed` on touchdown. Active ejectees continue flying to touchdown even after their
   originating carrier is destroyed.
7. **Escape hatch & report.** Run `SeatHooks::adjust_state`, verify every stored float is finite,
   sum `total_payload_mass` in ascending seat order, and return `SeatStepReport`.

## Seat capacity, boarding, leaving and mode gates

- **Capacity:** `1..=MAX_SEATS_PER_CARRIER` (256) seats per carrier. Boarding with no explicit seat
  picks the lowest-index enabled empty seat matching `preferred_role` and `allowed_roles`. When all
  matching enabled seats are occupied, boarding refuses with `carrier_full` (or `seat_occupied` for
  an explicit seat) unless `allow_displace: true` and `occupied_policy` is `DisplaceEject` or
  `DisplaceLeave`.
- **Mode gates (`ModeGate`):** `Always`, `SettledIn(states)`, `InStatesAllowMoving { states, min_elapsed }`,
  `NotMoving`, or `Hook(id)`. Use `SeatCarrier::step_with_mode_machine` with `ModeDriver` and
  `StepHooks` to step a carrier's `ModeMachine` and seat state together.
- **Controlled exit placement (`ExitPlacement`):**
  - `SeatOffset { local_offset }` and `CarrierOffset { local_offset }`;
  - `FormationRow { behind_offset, spacing, up_offset }`: centered row behind the carrier along
    `-forward_local` at distance `carrier_radius + behind_offset`, using exact `+ - *` arithmetic;
  - `CandidateOffsets { offsets, occupant_radius }`: probes `SeatWorld::is_exit_clear` in order,
    refusing with `exit_blocked` if every candidate is blocked.
- **Altitude rule (`LeaveAltitudeRule`):** `AlwaysLeave`, `ConvertToEjectAbove { max_height }`, or
  `RefuseAbove { max_height }`.

## Pilot ejection, flight and landing

- **Launch origin (`EjectOrigin`):** `SeatAnchor { up_offset, up_axis }`,
  `CarrierOrigin { up_offset, up_axis }`, or `LocalOffset(v)`.
- **Velocity inheritance (`VelocityInheritance`):** `None`, `CarrierLinear`, `RigidPoint`
  (`v + omega x (origin - carrier_pos)`), or `ScaledLinear { factor }`.
- **Launch velocity:** `v_inherited + up * up_speed + fwd * forward_speed + right * lateral_speed`,
  then optionally constrained against overhead roofs with `SeatWorld::constrain_roof` (which
  `FloorQueryWorld` connects directly to `motion::mesh_push::sweep_roofs` or
  `FloorQuery::ceiling_over`).
- **Deliberate eject effect (`DeliberateEjectEffect`):** `KeepCarrier` or
  `DestroyCarrier { scope: AnySeat | PilotSeat | LastOccupant }` (emits `CarrierScuttled` and
  triggers carrier destruction for remaining seats; non-deliberate ejects such as displacement keep
  the carrier intact).
- **Flight (`EjectFlightParams`):**
  - `gravity`: 3D acceleration vector (`Vec3`, supports low-g or zero-g worlds);
  - `drag`: `None`, `QuadraticTerminalY { terminal_speed, gravity_mag }`, `Linear { coefficient }`,
    or `Hook`;
  - `air_control`: active only when `v.y <= max_control_rise_speed`, steering horizontal velocity in
    `AccelCapped` or `LinearBlend` mode;
  - `landing`: triggers when `airborne_ticks >= min_airborne_ticks`, `v.y <= max_landing_vy`, and
    `pos.y <= floor.y + ground_snap_gap`. Steep slopes (`normal.y < min_normal_y`) slide under
    `SteepLandingRule::Slide` or land under `Land`. Impact speed (`DownwardY`, `AlongNormal`,
    `TotalSpeed`) feeds `FallDamageRule` (`None`, `Linear`, `Quadratic`, or `Hook`).

## Carrier destruction while occupied

`SeatCommand::DestroyCarrier` marks the carrier destroyed and resolves every occupied, boarding or
leaving seat in ascending seat index order via `CarrierDestroyedPolicy`:

- `EjectAll`: launches every occupant with `EjectReason::CarrierDestroyed`.
- `KillAll`: kills every occupant with `KillReason::CarrierDestroyed`.
- `ByRole { pilot, gunner, passenger, commander, custom }`: selects `Eject`, `Leave`, or `Kill` per
  role (a blocked `Leave` on a destroyed carrier falls back to `Eject`).
- `Hook(id)`: asks `SeatHooks::on_carrier_destroyed` per seat.

Subsequent `Board`, `Leave`, `SwitchSeat`, `Eject*`, `UnloadAll` or `DestroyCarrier` commands on a
destroyed carrier are refused with `carrier_destroyed`, while previously launched ejectees keep
stepping to touchdown.

## State, snapshot and hash

`SeatCarrierState` implements `DetState` (tag `RGSEAT01`, version 1) and `StateHash`, folding in
`CarrierSeatConfig::fingerprint()`. `SeatCarrier::from_state` refuses mismatched fingerprints,
wrong seat counts, or non-finite values. Restoring a snapshot mid-flight or mid-transition produces
bit-identical ticks and hashes to an uninterrupted run.

## Agent method: `detsim.seats_step`

`detsim.seats_step` is stateless. It steps one carrier (with optional `hatch_mode` `ModeMachine`
and per-seat articulated `mount`s) on a carrier moving at constant linear and angular velocity for
`steps` fixed ticks under a timed `script` of actions.

| Param | Meaning |
|---|---|
| `config` | Optional carrier overlay: `seats` array or `passenger_count` (default 4 passengers + 1 pilot), `carrier_radius`, `enter_range` (number or `"unlimited"`), `team_rule`, `occupied_policy`, `deliberate_eject_effect`, `destroyed_policy`, `hatch_mode`, `leave_profile`, `eject_profile`, `eject_flight`. |
| `carrier` | `{ position, rotation: [x, y, z, w], velocity, angular_velocity, team }`. |
| `world` | `{ floor_y, ceiling_y }` flat ground and optional flat ceiling in meters. |
| `script` | Up to 256 actions `{ at_tick, action, ... }`: `board`, `leave`, `switch_seat`, `eject`, `eject_seat`, `eject_all`, `unload_all`, `kill_occupant`, `destroy_carrier`, `set_seat_enabled`, `clear_landed`, `mode_request`, `mount_aim`, `eject_control`. |
| `dt` | Tick length in seconds, `(0, 1]` (default `1/60`). |
| `steps` | Ticks to step, `1..=100000` (default `1`). |
| `provider` | `pinned_libm` (default) or `portable_trig`. |
| `mode` | `strict` (default) or `fast`. Both produce identical hashes and bits. |
| `trace` | When `true`, returns one per-tick summary row (at most `4096` ticks). |

```json
{ "method": "detsim.seats_step", "params": {
  "config": {
    "passenger_count": 4,
    "hatch_mode": { "open_ticks": 6, "close_ticks": 4, "auto_unload_passengers": true },
    "destroyed_policy": "eject_all"
  },
  "carrier": { "position": [0.0, 1.0, 0.0], "velocity": [4.0, 0.0, -6.0] },
  "script": [
    { "at_tick": 0, "action": "mode_request", "state": 1 },
    { "at_tick": 8, "action": "board", "occupant": 1, "position": [0.0, 1.0, 0.0] },
    { "at_tick": 8, "action": "board", "occupant": 2, "position": [0.0, 1.0, 0.0] },
    { "at_tick": 12, "action": "eject", "occupant": 1 }
  ],
  "steps": 240 } }
```

The result has this shape:

```text
{ carrier: { position, rotation, forward, team, destroyed, abandoned, payload_mass, mode_report },
  capacity: { total, occupied, free },
  seats: [{ index, role, enabled, occupant, team, mass, phase, ticks_remaining, anchor, world, mount_report }],
  ejectees: [{ occupant, seat_index, phase, position, velocity, rotation, airborne_ticks, peak_y, landing }],
  events: [...], state_hash, steps, dt, provider, mode, trace? }
```

| Error | When |
|---|---|
| `seats_bad_params` | An unknown, missing, wrong-typed or non-finite field, a `CarrierSeatConfig::validate` failure, or a step overflow. `data.field` names the field. |
| `seats_steps_limit` | `steps` outside `1..=100000`, `trace: true` with `steps > 4096`, or `script` longer than `256` items. |

## Tests

- `cargo test -p regia_phys_core --lib seats` runs the unit tests covering validation, capacity,
  range/team/role rules, timed board/leave/switch, hatch mode gating and formation auto-unload,
  articulated gunner mounts, ejection launch velocity, drag, air steering, roof constraints, sloped
  `FloorQueryWorld` landing, carrier destruction policies, hooks, runtime contract rollback and
  snapshot restore.
- `cargo test -p regia_phys_core --test seats_golden` runs the 600-tick cross-architecture
  determinism golden for both `PinnedLibm` and `PortableTrig`, asserting tick-by-tick `Mode::Strict`
  equals `Mode::Fast`, mid-run snapshot restore parity, and locked cross-architecture hash words.
- `cargo test -p regia_agent_sim --lib det_seats` runs the agent surface tests.
