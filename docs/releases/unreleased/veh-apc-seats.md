# Release fragment: deterministic vehicle seats, APC board/eject and pilot ejection (ADR-15582)

## New

- **`regia_phys_core::seats`** (ADR-15582): deterministic lockstep vehicle seats built on
  `regia_phys_core::mount` (ADR-14257) and `regia_phys_core::modes` (ADR-14258):
  - `CarrierSeatConfig` and `SeatDef` (`1..=MAX_SEATS_PER_CARRIER` seats per carrier, typed
    `SeatRole`, `local_frame` composed via `mount::compose`, optional articulated `MountSettings`
    for gunner/turret stations, range/team/role filters, instant or timed boarding/leaving ticks,
    seat switching, and pickup displacement via `OccupiedPolicy`).
  - Timed hatch/ramp/deploy integration via `ModeGate`, `AutoUnloadRule`, `hatch_mode_def`,
    `ModeDriver`, and `SeatCarrier::step_with_mode_machine` (e.g. troop carriers automatically
    unloading passengers in a centered rear `FormationRow` when their deploy mode settles).
  - Controlled exits (`LeaveProfile`, `ExitPlacement::{SeatOffset, CarrierOffset, FormationRow,
    CandidateOffsets}`, `LeaveAltitudeRule::{AlwaysLeave, ConvertToEjectAbove, RefuseAbove}`).
  - Pilot ejection launch, flight and landing (`EjectProfile`, `EjectOrigin`, `VelocityInheritance`,
    `EjectFlightParams`, `DragRule`, `AirControlParams`, `LandingRule`, `FallDamageRule`,
    `EjectedBody`, `step_ejectee`, `SeatWorld`, `FlatFloorWorld`, `FloorQueryWorld` bridging
    `FloorQuery` and `motion::mesh_push::sweep_roofs`).
  - Carrier destruction while occupied (`SeatCommand::DestroyCarrier`, `CarrierDestroyedPolicy::{
    EjectAll, KillAll, ByRole, Hook}`, `DeliberateEjectEffect::{KeepCarrier, DestroyCarrier}`),
    with airborne ejectees continuing flight to touchdown after carrier destruction.
  - Canonical `DetState` (`RGSEAT01`, version 1) and `StateHash` for `SeatCarrierState` and
    `EjectedBody`, with configuration fingerprinting and atomic rollback on refused step inputs.
- **Cross-architecture determinism golden** `crates/regia_phys_core/tests/seats_golden.rs` locking
  `PinnedLibm` and `PortableTrig` words across `Mode::Strict` and `Mode::Fast` with mid-run
  snapshot restore.
- **Agent method `detsim.seats_step`** (`crates/regia_agent/src/det_seats.rs`, error codes
  `seats_bad_params` and `seats_steps_limit`) and guide page `book/agents/phys-seats.md`.

## Changed

- None.

## Fixed

- None.

## Upgrade

- Additive only:
  - New public module `regia_phys_core::seats`.
  - New stateless agent-protocol method `detsim.seats_step` (`detsim_seats_step`), guide topic
    `phys-seats`, and error codes `seats_bad_params`, `seats_steps_limit`.
- No existing struct field, enum variant, content format, CLI command or feature flag changed.

## Known issues

- `SeatCarrierState` is snapshotted standalone via `DetState` (like `MountState` and `ModeState`);
  attaching carriers to `World` snapshots is deferred until full world-level vehicle integration.
- `cargo xtask det-golden` does not yet invoke `seats_golden` automatically; run it directly with
  `cargo test -p regia_phys_core --test seats_golden`.
