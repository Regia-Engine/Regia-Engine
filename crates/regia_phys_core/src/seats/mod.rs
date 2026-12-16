// SPDX-License-Identifier: MPL-2.0
//! Deterministic vehicle seats, troop-carrier boarding/unloading, and pilot ejection with launch
//! velocity and landing (ADR-15582).
//!
//! Built directly on the articulated mount kinematics of [`crate::mount`] (ADR-14257) and the timed
//! mode machine of [`crate::modes`] (ADR-14258):
//!
//! - **Seat frames and articulated stations ([`crate::mount`]).** Every seat anchor is placed on
//!   the carrier with `mount::compose(carrier_pose, seat.local_frame)` (exact quaternion/vector
//!   evaluation order, no renormalization). A gunner or turret seat attaches a [`crate::mount::MountSettings`]
//!   whose base parent poses are `compose(carrier.before, seat.local_frame)` and
//!   `compose(carrier.after, seat.local_frame)`, stepped deterministically every tick.
//! - **Hatch, ramp and deploy gating ([`crate::modes`]).** Boarding, controlled leaving and manual
//!   ejection each carry a [`ModeGate`] evaluated against the carrier's [`crate::modes::ModeReport`].
//!   [`AutoUnloadRule`] unloads matching seats automatically when the carrier's mode machine enters
//!   or settles in a deploy state (for example an APC opening its rear ramp). [`hatch_mode_def`]
//!   builds a ready-to-compile two-state [`crate::modes::MachineDef`] (`Closed` ↔ `Open`).
//! - **Seat capacity and lifecycle.** A carrier defines `1..=MAX_SEATS_PER_CARRIER` typed seats
//!   ([`SeatRole`]), with optional range checks, team rules, role masks, seat switching, pickup
//!   displacement ([`OccupiedPolicy`]), and instant (`0` ticks) or timed (`> 0` ticks) boarding and
//!   exiting.
//! - **Pilot ejection, airborne flight and landing.** Ejecting launches an [`EjectedBody`] from a
//!   parameterized [`EjectOrigin`] with [`VelocityInheritance`] + launch velocity along
//!   `launch_axis`/`forward_local`/`right_local`, constrained against overhead roofs via
//!   [`SeatWorld::constrain_roof`]. Subsequent ticks integrate gravity, parameterized [`DragRule`],
//!   rise-speed-gated [`AirControlParams`], roof sweeps, and [`FloorQuery`](crate::query::floor::FloorQuery)
//!   touchdown with [`LandingRule`] and [`FallDamageRule`].
//! - **Carrier destruction while occupied.** [`SeatCommand::DestroyCarrier`] (and optional
//!   deliberate-eject scuttling via [`DeliberateEjectEffect::DestroyCarrier`]) resolves every
//!   occupied, boarding or leaving seat in ascending seat index order according to
//!   [`CarrierDestroyedPolicy`] (`EjectAll`, `KillAll`, `ByRole`, or `Hook`). Already-launched
//!   ejectees continue their deterministic flight and landing on later ticks even after the carrier
//!   is destroyed.
//!
//! # One tick, exactly
//!
//! [`SeatCarrier::step`] validates all inputs upfront (leaving state unchanged on error), then runs
//! these stages in order:
//!
//! 1. **Tick advance.** `tick ← tick.saturating_add(1)`. Sample `carrier_pose` from `pose.before`
//!    or `pose.after` according to `config.pose_sample`. Record `existing_ejectees = ejectees.len()`
//!    so newly launched ejectees keep their exact launch pose/velocity on the launch tick and start
//!    ballistic flight on the next tick.
//! 2. **In-progress timers.** For each seat `0..seats.len()` (when `!destroyed`), advance
//!    `Boarding` and `Leaving` countdowns; `remaining_ticks <= 1` completes the transition.
//! 3. **Mode auto-unload.** When `!destroyed` and `config.auto_unload` fires from `mode_events` or
//!    `mode_report`, unload all eligible seated slots in ascending seat index order as one batch.
//! 4. **Commands.** Execute `input.commands` in slice order (`Board`, `Leave`, `SwitchSeat`,
//!    `EjectOccupant`, `EjectSeat`, `EjectAll`, `UnloadAll`, `KillOccupant`, `DestroyCarrier`,
//!    `SetSeatEnabled`, `ClearLandedEjectees`).
//! 5. **Seat world poses & mounts.** For each seat `0..seats.len()`, compute
//!    `anchor = compose(sampled, seat.local_frame)` and step any articulated [`crate::mount::MountSettings`].
//! 6. **Ejectee flight & landing.** For each ejectee in `0..existing_ejectees` still `Airborne`,
//!    call [`step_ejectee`] in ascending ejection order and emit [`SeatEvent::Landed`] on touchdown.
//! 7. **Escape hatch & report.** Call [`SeatHooks::adjust_state`], verify every stored float is
//!    finite, sum `total_payload_mass` in ascending seat order, and return [`SeatStepReport`].
//!
//! # Determinism
//!
//! Every calculation is scalar `f32` (`+ - * /`, no `mul_add`, no std float transcendentals or
//! host-dependent `min`/`max`/`clamp`); square roots and `atan2` go through [`crate::DetMath`],
//! extrema through [`crate::float`], and every loop runs in ascending index order.
//! [`SeatCarrierState`] implements [`crate::Snapshot`] (tag `RGSEAT01`, version 1) and
//! [`crate::StateHash`] with the configuration fingerprint folded in; restoring a snapshot and
//! stepping forward produces bit-identical states and hashes in [`crate::Mode::Strict`] and
//! [`crate::Mode::Fast`] across x86_64 and aarch64.
//!
//! ```
//! use regia_phys_core::linalg::{Transform, Vec3};
//! use regia_phys_core::mount::NoHooks as NoMountHooks;
//! use regia_phys_core::seats::{
//!     CarrierId, CarrierPose, CarrierSeatConfig, FlatFloorWorld, NoSeatHooks, OccupantId,
//!     SeatCarrier, SeatCommand, SeatEvent, SeatStepInput,
//! };
//! use regia_phys_core::{Mode, PinnedLibm};
//!
//! let mut carrier = SeatCarrier::new(CarrierId(1), CarrierSeatConfig::troop_carrier(4))
//!     .expect("valid carrier config");
//! let world = FlatFloorWorld::at(0.0);
//! let pose = CarrierPose::fixed(Transform::new(Vec3::new(0.0, 1.0, 0.0), Default::default()));
//! let board = [SeatCommand::Board {
//!     occupant: OccupantId(7),
//!     team: 1,
//!     role_bits: u32::MAX,
//!     mass: 85.0,
//!     position: Vec3::new(0.0, 0.0, 1.0),
//!     preferred_seat: None,
//!     preferred_role: None,
//!     allow_displace: false,
//! }];
//! let mut events = Vec::new();
//! let _fp = Mode::Strict.enter_step();
//! let input = SeatStepInput {
//!     pose,
//!     commands: &board,
//!     seat_aims: &[],
//!     eject_inputs: &[],
//!     mode_report: None,
//!     mode_events: &[],
//!     dt: 1.0 / 60.0,
//! };
//! carrier
//!     .step(&PinnedLibm, &world, &mut NoSeatHooks, &mut NoMountHooks, &input, &mut events)
//!     .expect("step succeeds");
//! assert!(events.iter().any(|e| matches!(e, SeatEvent::Boarded { seat: 0, occupant: OccupantId(7) })));
//! ```

mod carrier;
mod codec;
mod def;
mod eject;

#[cfg(test)]
mod tests;

pub use carrier::{
    CarrierPose, EjectReason, GateKind, KillReason, LeaveReason, ModeDriver, NoSeatHooks, SeatCarrier,
    SeatCarrierState, SeatCommand, SeatEvent, SeatHooks, SeatPhase, SeatRefusal, SeatSlotState,
    SeatStepInput, SeatStepReport, SeatWorldPose, StepHooks, is_landing_surface_walkable, mode_gate_is_open,
    state_id_in_gate,
};
pub use def::{
    AutoUnloadRoles, AutoUnloadRule, AutoUnloadTrigger, CarrierDestroyedPolicy, CarrierId, CarrierSeatConfig,
    DEFAULT_ENTER_RANGE, DEFAULT_FORWARD_LOCAL, DEFAULT_OCCUPANT_MASS, DEFAULT_RIGHT_LOCAL,
    DeliberateEjectEffect, DeliberateEjectScope, DestroyedSeatAction, EjectOrigin, EjectProfile,
    ExitOrientation, ExitPlacement, HATCH_STATE_CLOSED, HATCH_STATE_OPEN, HatchModeParams, LeaveAltitudeRule,
    LeaveProfile, MAX_CANDIDATE_EXITS, MAX_EJECTEES_PER_CARRIER, MAX_GATE_STATES, MAX_SEATS_PER_CARRIER,
    ModeGate, OccupantId, OccupiedPolicy, RangeOrigin, RangeRule, SeatDef, SeatError, SeatRole, TeamRule,
    UpAxis, VelocityInheritance, hatch_mode_def,
};
pub use eject::{
    AirControlMode, AirControlParams, DragRule, EjectFlightParams, EjectHooks, EjectInput, EjectStepReport,
    EjectedBody, EjecteePhase, FallDamageRule, FlatFloorWorld, FloorQueryWorld, ImpactSpeedRule, LandingInfo,
    LandingRule, LandingStopRule, NoEjectHooks, SeatWorld, SteepLandingRule, step_ejectee,
    upright_from_forward,
};
