// SPDX-License-Identifier: MPL-2.0
//! Deterministic seat carrier runtime: boarding, leaving, switching, mode-machine gating,
//! articulated seat mounts, ejection launch, and carrier destruction (ADR-15582).

use crate::det_math::DetMath;
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::modes::{
    ApplyPoint, Direction, HookId, ModeBody, ModeEvent, ModeHooks, ModeMachine, ModeReport, PhaseReport,
    StateId,
};
use crate::mount::{Aim, MountHooks, MountState, MountStepReport, ParentPoses, ParentSample, compose};
use crate::query::floor::FloorSample;

use super::def::{
    AutoUnloadRoles, AutoUnloadTrigger, CarrierDestroyedPolicy, CarrierId, CarrierSeatConfig,
    DeliberateEjectEffect, DeliberateEjectScope, DestroyedSeatAction, EjectOrigin, EjectProfile,
    ExitOrientation, ExitPlacement, LeaveAltitudeRule, LeaveProfile, MAX_EJECTEES_PER_CARRIER, ModeGate,
    OccupantId, OccupiedPolicy, RangeOrigin, RangeRule, SeatError, SeatRole, TeamRule, UpAxis,
    VelocityInheritance, check, finite_transform, finite_vec,
};
use super::eject::{
    EjectHooks, EjectInput, EjectedBody, EjecteePhase, LandingInfo, SeatWorld, normalize_or, step_ejectee,
    upright_from_forward,
};

/// Carrier kinematic pose and velocities supplied each tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CarrierPose {
    /// Carrier transform before this tick's physics step.
    pub before: Transform,
    /// Carrier transform after this tick's physics step.
    pub after: Transform,
    /// Carrier world linear velocity, m/s.
    pub linear_velocity: Vec3,
    /// Carrier world angular velocity, rad/s.
    pub angular_velocity: Vec3,
}

impl CarrierPose {
    /// A stationary carrier at `pose` with zero velocity.
    #[must_use]
    pub const fn fixed(pose: Transform) -> Self {
        Self {
            before: pose,
            after: pose,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        }
    }
}

/// Lifecycle phase of a single seat slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SeatPhase {
    /// No occupant is assigned to this seat.
    #[default]
    Empty,
    /// An occupant is boarding and completes after `remaining_ticks` acting ticks.
    Boarding {
        /// Remaining whole ticks until `Seated` (`>= 1`).
        remaining_ticks: u32,
    },
    /// Occupant is fully seated and carried by the vehicle.
    Seated,
    /// Occupant is exiting and disembarks after `remaining_ticks` acting ticks.
    Leaving {
        /// Remaining whole ticks until exit completes (`>= 1`).
        remaining_ticks: u32,
    },
}

impl StateHash for SeatPhase {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Empty => mix.u64(0),
            Self::Boarding { remaining_ticks } => {
                mix.u64(1);
                mix.u64(u64::from(remaining_ticks));
            }
            Self::Seated => mix.u64(2),
            Self::Leaving { remaining_ticks } => {
                mix.u64(3);
                mix.u64(u64::from(remaining_ticks));
            }
        }
    }
}

/// Persistent lockstep state of one seat slot on a carrier.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SeatSlotState {
    /// Occupant currently assigned to this slot, if any.
    pub occupant: Option<OccupantId>,
    /// Team identifier of the occupant (`0` when empty).
    pub team: u16,
    /// Occupant role bitmask recorded at boarding (`0` when empty).
    pub role_bits: u32,
    /// Occupant mass contribution in kilograms (`0.0` when empty).
    pub mass: f32,
    /// Current seat phase (`Empty`, `Boarding`, `Seated`, `Leaving`).
    pub phase: SeatPhase,
    /// Articulated mount state for turret/gunner seats (ADR-14257).
    pub mount_state: MountState,
    /// Runtime enable flag (initialized from [`super::SeatDef::enabled`]).
    pub enabled: bool,
}

impl StateHash for SeatSlotState {
    fn hash_into(&self, mix: &mut Mix) {
        match self.occupant {
            None => mix.u64(0),
            Some(id) => {
                mix.u64(1);
                id.hash_into(mix);
            }
        }
        mix.u64(u64::from(self.team));
        mix.u64(u64::from(self.role_bits));
        self.mass.hash_into(mix);
        self.phase.hash_into(mix);
        self.mount_state.hash_into(mix);
        self.enabled.hash_into(mix);
    }
}

/// Complete serializable lockstep state of one [`SeatCarrier`].
#[derive(Clone, Debug, PartialEq)]
pub struct SeatCarrierState {
    /// Stable carrier identifier.
    pub carrier_id: CarrierId,
    /// Fingerprint of the [`CarrierSeatConfig`] this state belongs to.
    pub config_fingerprint: u64,
    /// Whole ticks stepped by this carrier.
    pub tick: u64,
    /// Carrier team identifier (`0` = neutral/unassigned).
    pub team: u16,
    /// True after destruction or deliberate scuttling.
    pub destroyed: bool,
    /// True when the carrier was previously crewed and is now empty while still intact.
    pub abandoned: bool,
    /// Per-seat slot states in ascending seat index order.
    pub seats: Vec<SeatSlotState>,
    /// Ejectees launched from this carrier, in ascending ejection order.
    pub ejectees: Vec<EjectedBody>,
}

impl StateHash for SeatCarrierState {
    fn hash_into(&self, mix: &mut Mix) {
        self.carrier_id.hash_into(mix);
        mix.u64(self.config_fingerprint);
        mix.u64(self.tick);
        mix.u64(u64::from(self.team));
        self.destroyed.hash_into(mix);
        self.abandoned.hash_into(mix);
        mix.u64(self.seats.len() as u64);
        for slot in &self.seats {
            slot.hash_into(mix);
        }
        mix.u64(self.ejectees.len() as u64);
        for ej in &self.ejectees {
            ej.hash_into(mix);
        }
    }
}

/// Which operation is checking a [`ModeGate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GateKind {
    /// Boarding a seat.
    Board,
    /// Controlled leaving or unloading.
    Leave,
    /// Emergency or manual ejection.
    Eject,
}

/// Deterministic command submitted to [`SeatCarrier::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SeatCommand {
    /// Attempt to board `occupant` into a carrier seat.
    Board {
        /// Occupant entering the carrier.
        occupant: OccupantId,
        /// Team id of the occupant.
        team: u16,
        /// Occupant role bitmask checked against `SeatDef::allowed_roles`.
        role_bits: u32,
        /// Occupant mass in kilograms (`0.0` falls back to `SeatDef::default_occupant_mass`).
        mass: f32,
        /// Occupant world position checked against the boarding range rule.
        position: Vec3,
        /// Explicit seat index, or `None` to pick the lowest matching open seat.
        preferred_seat: Option<u16>,
        /// Role filter when `preferred_seat` is `None`.
        preferred_role: Option<SeatRole>,
        /// Allow displacing a seated occupant when `CarrierSeatConfig::occupied_policy` permits it.
        allow_displace: bool,
    },
    /// Controlled exit for `occupant`.
    Leave {
        /// Occupant leaving the carrier.
        occupant: OccupantId,
    },
    /// Move `occupant` from their current seat to `target_seat` on the same carrier.
    SwitchSeat {
        /// Occupant switching seats.
        occupant: OccupantId,
        /// Destination seat index.
        target_seat: u16,
    },
    /// Eject `occupant` with launch velocity.
    EjectOccupant {
        /// Occupant to eject.
        occupant: OccupantId,
        /// True for a deliberate pilot-initiated eject (may scuttle per config).
        deliberate: bool,
    },
    /// Eject whoever occupies `seat` with launch velocity.
    EjectSeat {
        /// Seat index to eject.
        seat: u16,
        /// True for a deliberate eject.
        deliberate: bool,
    },
    /// Eject every occupied seat on the carrier in ascending seat index order.
    EjectAll {
        /// True for a deliberate eject.
        deliberate: bool,
    },
    /// Controlled disembark of every seated occupant matching `roles` as one formation batch.
    UnloadAll {
        /// Which roles to disembark.
        roles: AutoUnloadRoles,
    },
    /// Kill `occupant` inside their seat (e.g. direct cockpit hit) while keeping the carrier intact.
    KillOccupant {
        /// Seated occupant killed.
        occupant: OccupantId,
    },
    /// Destroy the carrier, resolving all occupied/boarding/leaving seats via
    /// [`CarrierSeatConfig::destroyed_policy`].
    DestroyCarrier,
    /// Enable or disable a specific seat slot at runtime.
    SetSeatEnabled {
        /// Seat index.
        seat: u16,
        /// New enabled flag.
        enabled: bool,
    },
    /// Drop all `Landed` ejectees from `state.ejectees` while keeping `Airborne` ejectees.
    ClearLandedEjectees,
}

/// Reason a seat command was refused without mutating occupancy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SeatRefusal {
    /// Carrier is already destroyed.
    CarrierDestroyed,
    /// Carrier's mode-machine gate is closed for this operation.
    CarrierGateClosed,
    /// Requested seat index is out of bounds.
    SeatOutOfRange,
    /// Target seat is disabled (or no enabled matching seat exists).
    SeatDisabled,
    /// Specific requested seat is already occupied.
    SeatOccupied,
    /// All matching seats are occupied (seat capacity reached).
    CarrierFull,
    /// Occupant already occupies a seat on this carrier.
    AlreadySeated,
    /// Occupant is not seated on this carrier (or requested seat is empty).
    NotSeated,
    /// Occupant position is beyond boarding range.
    OutOfRange,
    /// Occupant role bits or requested role do not match any available seat.
    RoleMismatch,
    /// Occupant team does not satisfy [`TeamRule`].
    TeamMismatch,
    /// Controlled exit placement found no clear exit point.
    ExitBlocked,
    /// Carrier height above ground exceeds [`LeaveAltitudeRule::RefuseAbove`].
    ExitAltitudeRefused,
    /// Source or target seat disallows switching.
    SwitchNotAllowed,
    /// Seat is currently mid-boarding or mid-leaving.
    SeatBusy,
    /// Game hook refused the command.
    BlockedByHook,
}

impl SeatRefusal {
    /// Stable lowercase ASCII identifier for reports and agent responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CarrierDestroyed => "carrier_destroyed",
            Self::CarrierGateClosed => "carrier_gate_closed",
            Self::SeatOutOfRange => "seat_out_of_range",
            Self::SeatDisabled => "seat_disabled",
            Self::SeatOccupied => "seat_occupied",
            Self::CarrierFull => "carrier_full",
            Self::AlreadySeated => "already_seated",
            Self::NotSeated => "not_seated",
            Self::OutOfRange => "out_of_range",
            Self::RoleMismatch => "role_mismatch",
            Self::TeamMismatch => "team_mismatch",
            Self::ExitBlocked => "exit_blocked",
            Self::ExitAltitudeRefused => "exit_altitude_refused",
            Self::SwitchNotAllowed => "switch_not_allowed",
            Self::SeatBusy => "seat_busy",
            Self::BlockedByHook => "blocked_by_hook",
        }
    }
}

/// Cause of an occupant ejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EjectReason {
    /// Explicit eject command.
    Manual,
    /// Displaced by a boarding occupant under [`OccupiedPolicy::DisplaceEject`].
    Displaced,
    /// Launched because the carrier was destroyed while occupied.
    CarrierDestroyed,
    /// Controlled leave converted to eject by [`LeaveAltitudeRule::ConvertToEjectAbove`].
    HighAltitudeLeave,
}

impl EjectReason {
    /// Stable lowercase ASCII identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Displaced => "displaced",
            Self::CarrierDestroyed => "carrier_destroyed",
            Self::HighAltitudeLeave => "high_altitude_leave",
        }
    }
}

/// Cause of a controlled exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LeaveReason {
    /// Explicit leave command.
    Manual,
    /// Disembarked by `UnloadAll` or [`super::AutoUnloadRule`].
    AutoUnload,
    /// Displaced by a boarding occupant under [`OccupiedPolicy::DisplaceLeave`].
    Displaced,
    /// Disembarked because the carrier was destroyed under [`DestroyedSeatAction::Leave`].
    CarrierDestroyed,
}

impl LeaveReason {
    /// Stable lowercase ASCII identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::AutoUnload => "auto_unload",
            Self::Displaced => "displaced",
            Self::CarrierDestroyed => "carrier_destroyed",
        }
    }
}

/// Cause of a seated occupant death.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KillReason {
    /// Killed by an external attack while seated (`KillOccupant`).
    External,
    /// Killed by carrier destruction (`CarrierDestroyedPolicy::KillAll` / `ByRole` / `Hook`).
    CarrierDestroyed,
}

impl KillReason {
    /// Stable lowercase ASCII identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::External => "external",
            Self::CarrierDestroyed => "carrier_destroyed",
        }
    }
}

/// Deterministic event emitted during [`SeatCarrier::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SeatEvent {
    /// Timed boarding began (`board_ticks > 0`).
    BoardStarted {
        /// Seat index.
        seat: u16,
        /// Boarding occupant.
        occupant: OccupantId,
        /// Ticks until seated.
        ticks: u32,
    },
    /// Occupant is now seated in `seat`.
    Boarded {
        /// Seat index.
        seat: u16,
        /// Seated occupant.
        occupant: OccupantId,
    },
    /// Timed controlled exit began (`leave_ticks > 0`).
    LeaveStarted {
        /// Seat index.
        seat: u16,
        /// Exiting occupant.
        occupant: OccupantId,
        /// Ticks until exit completes.
        ticks: u32,
    },
    /// Occupant left the carrier via controlled exit.
    Left {
        /// Seat index vacated.
        seat: u16,
        /// Exiting occupant.
        occupant: OccupantId,
        /// World exit position, meters.
        position: Vec3,
        /// World exit orientation.
        rotation: Quaternion,
        /// World exit linear velocity, m/s.
        velocity: Vec3,
        /// Cause of exit.
        reason: LeaveReason,
    },
    /// Seated occupant moved between two seats on the same carrier.
    SwitchedSeat {
        /// Occupant who moved.
        occupant: OccupantId,
        /// Previous seat index.
        from_seat: u16,
        /// New seat index.
        to_seat: u16,
    },
    /// Occupant was launched out of `seat` into airborne flight.
    Ejected {
        /// Seat index vacated.
        seat: u16,
        /// Ejected occupant.
        occupant: OccupantId,
        /// Launch world position, meters.
        position: Vec3,
        /// Launch world orientation.
        rotation: Quaternion,
        /// Launch world linear velocity, m/s.
        velocity: Vec3,
        /// Cause of ejection.
        reason: EjectReason,
    },
    /// Airborne ejectee completed touchdown on a floor.
    Landed {
        /// Carrier the ejectee originated from.
        carrier_id: CarrierId,
        /// Seat index originally vacated.
        seat: u16,
        /// Landed occupant.
        occupant: OccupantId,
        /// Touchdown world position, meters.
        position: Vec3,
        /// Impact speed, damage and surface metadata.
        landing: LandingInfo,
    },
    /// Seated occupant died inside the carrier.
    OccupantKilled {
        /// Seat index vacated.
        seat: u16,
        /// Killed occupant.
        occupant: OccupantId,
        /// Cause of death.
        reason: KillReason,
    },
    /// Deliberate eject triggered carrier scuttling before destruction ran.
    CarrierScuttled {
        /// Scuttled carrier.
        carrier_id: CarrierId,
        /// Seat whose deliberate eject caused the scuttle.
        seat: u16,
        /// Occupant who triggered the scuttle.
        occupant: OccupantId,
    },
    /// Carrier transitioned to destroyed and finished resolving every occupied seat.
    CarrierDestroyed {
        /// Destroyed carrier.
        carrier_id: CarrierId,
    },
    /// A command was refused without changing occupancy.
    Refused {
        /// Relevant occupant if any.
        occupant: Option<OccupantId>,
        /// Relevant seat index if any.
        seat: Option<u16>,
        /// Refusal reason.
        reason: SeatRefusal,
    },
}

/// World-space pose and optional articulated mount report of one seat at the end of a tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeatWorldPose {
    /// Seat index.
    pub seat: u16,
    /// World seat anchor (`compose(sampled_carrier_pose, seat.local_frame)`).
    pub anchor: Transform,
    /// World seat/muzzle frame (`mount_report.muzzle` for articulated seats, else `anchor`).
    pub world: Transform,
    /// Articulated mount step report (ADR-14257) for seats with `MountSettings`.
    pub mount_report: Option<MountStepReport>,
}

/// Summary returned by [`SeatCarrier::step`].
#[derive(Clone, Debug, PartialEq)]
pub struct SeatStepReport {
    /// Carrier tick after this step.
    pub tick: u64,
    /// World pose of every seat in ascending seat index order.
    pub seat_poses: Vec<SeatWorldPose>,
    /// Total occupant mass currently aboard (`Boarding`, `Seated`, or `Leaving`), kilograms.
    pub total_payload_mass: f32,
    /// Number of currently occupied seats.
    pub occupied_count: u16,
    /// Number of currently free enabled seats.
    pub free_count: u16,
    /// Number of currently airborne ejectees tracked by this carrier.
    pub airborne_ejectees: usize,
    /// Number of currently landed ejectees tracked by this carrier.
    pub landed_ejectees: usize,
}

/// Per-tick inputs passed to [`SeatCarrier::step`].
pub struct SeatStepInput<'a> {
    /// Carrier transforms and velocities for this tick.
    pub pose: CarrierPose,
    /// Commands executed in slice order.
    pub commands: &'a [SeatCommand],
    /// Per-seat aims for articulated turret/gunner seats (`(seat_index, Aim)`).
    pub seat_aims: &'a [(u16, Aim)],
    /// Per-occupant air-steering inputs for active airborne ejectees.
    pub eject_inputs: &'a [(OccupantId, EjectInput)],
    /// Optional report from the carrier's timed [`ModeMachine`] (ADR-14258).
    pub mode_report: Option<&'a ModeReport>,
    /// Events emitted by the carrier's timed [`ModeMachine`] on this tick.
    pub mode_events: &'a [ModeEvent],
    /// Fixed tick length in seconds (`> 0`).
    pub dt: f32,
}

/// Deterministic rule hooks for [`SeatCarrier::step`].
///
/// Extends [`EjectHooks`] with seat gate, boarding, destruction, and state escape-hatch hooks.
pub trait SeatHooks: EjectHooks {
    /// Gate predicate for [`ModeGate::Hook`]. Default returns `true`.
    fn allow_gate(&mut self, hook: HookId, kind: GateKind, mode_report: Option<&ModeReport>) -> bool {
        let _ = (hook, kind, mode_report);
        true
    }

    /// Extra boarding predicate run after capacity, range, team and gate checks. Default `true`.
    fn allow_board(&mut self, carrier_id: CarrierId, seat: u16, occupant: OccupantId, team: u16) -> bool {
        let _ = (carrier_id, seat, occupant, team);
        true
    }

    /// Per-seat fate for [`CarrierDestroyedPolicy::Hook`]. Default [`DestroyedSeatAction::Eject`].
    fn on_carrier_destroyed(
        &mut self,
        hook: HookId,
        carrier_id: CarrierId,
        seat: u16,
        role: SeatRole,
        occupant: OccupantId,
    ) -> DestroyedSeatAction {
        let _ = (hook, carrier_id, seat, role, occupant);
        DestroyedSeatAction::Eject
    }

    /// Escape hatch called at the end of [`SeatCarrier::step`] before building the report.
    fn adjust_state(&mut self, state: &mut SeatCarrierState, dt: f32) {
        let _ = (state, dt);
    }
}

/// Default no-op hook set for [`SeatHooks`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSeatHooks;

impl EjectHooks for NoSeatHooks {}
impl SeatHooks for NoSeatHooks {}

/// Mode-machine runtime driver passed to [`SeatCarrier::step_with_mode_machine`] (ADR-14258).
pub struct ModeDriver<'a, MB: ModeBody, MO: ModeHooks> {
    /// Carrier's timed mode machine (for example an APC hatch/deploy machine).
    pub machine: &'a mut ModeMachine,
    /// Body seam updated by `machine`.
    pub body: &'a mut MB,
    /// Hooks queried by `machine`.
    pub hooks: &'a MO,
    /// Sink receiving [`ModeEvent`]s emitted on this tick.
    pub events: &'a mut Vec<ModeEvent>,
}

/// Pair of seat and articulated-mount hooks passed to [`SeatCarrier::step_with_mode_machine`].
pub struct StepHooks<'a, SH: SeatHooks + ?Sized, MH: MountHooks + ?Sized> {
    /// Seat gate, boarding, destruction, drag and fall-damage hooks.
    pub seat: &'a mut SH,
    /// Articulated mount hooks (ADR-14257).
    pub mount: &'a mut MH,
}

struct TickCtx<'a, M: DetMath + ?Sized, W: SeatWorld + ?Sized> {
    math: &'a M,
    world: &'a W,
    sampled: Transform,
    pose: CarrierPose,
    mode_report: Option<&'a ModeReport>,
    /// Ejectees launched this tick; they are the last ones of the list.
    launched: core::cell::Cell<usize>,
}

/// Deterministic carrier managing seats, articulated mounts (ADR-14257), timed mode gates
/// (ADR-14258), ejection launch, airborne flight and landing.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatCarrier {
    config: CarrierSeatConfig,
    state: SeatCarrierState,
}

impl SeatCarrier {
    /// Create a fresh empty carrier from a validated [`CarrierSeatConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`SeatError`] if `config.validate()` fails.
    pub fn new(carrier_id: CarrierId, config: CarrierSeatConfig) -> Result<Self, SeatError> {
        config.validate()?;
        let fingerprint = config.fingerprint();
        let seats = config
            .seats
            .iter()
            .map(|def| SeatSlotState {
                enabled: def.enabled,
                ..SeatSlotState::default()
            })
            .collect();
        let state = SeatCarrierState {
            carrier_id,
            config_fingerprint: fingerprint,
            tick: 0,
            team: 0,
            destroyed: false,
            abandoned: false,
            seats,
            ejectees: Vec::new(),
        };
        Ok(Self { config, state })
    }

    /// Restore a carrier from a saved [`SeatCarrierState`] after validating `config` and matching
    /// fingerprints and seat counts.
    ///
    /// # Errors
    ///
    /// Refuses an invalid config, mismatched config fingerprint, mismatched seat count, or
    /// non-finite state values.
    pub fn from_state(config: CarrierSeatConfig, state: SeatCarrierState) -> Result<Self, SeatError> {
        config.validate()?;
        check(
            state.config_fingerprint == config.fingerprint(),
            "state.config_fingerprint",
            "config_mismatch",
            "saved state belongs to a different CarrierSeatConfig",
        )?;
        check(
            state.seats.len() == config.seats.len(),
            "state.seats",
            "seat_count_mismatch",
            "saved seat count does not match config",
        )?;
        check(
            state.ejectees.len() <= MAX_EJECTEES_PER_CARRIER,
            "state.ejectees",
            "too_many_ejectees",
            "saved ejectee count exceeds MAX_EJECTEES_PER_CARRIER",
        )?;
        validate_carrier_state(&state)?;
        Ok(Self { config, state })
    }

    /// Read the immutable carrier configuration.
    #[must_use]
    pub fn config(&self) -> &CarrierSeatConfig {
        &self.config
    }

    /// Read the lockstep carrier state (implements `DetState` and `StateHash`).
    #[must_use]
    pub fn state(&self) -> &SeatCarrierState {
        &self.state
    }

    /// Set the carrier's initial or current team identifier.
    pub fn set_team(&mut self, team: u16) {
        self.state.team = team;
    }

    /// Total number of seats defined on this carrier.
    #[must_use]
    pub fn capacity(&self) -> u16 {
        self.state.seats.len() as u16
    }

    /// Number of seats currently occupied (including `Boarding` and `Leaving`).
    #[must_use]
    pub fn occupied_count(&self) -> u16 {
        self.state.seats.iter().filter(|s| s.occupant.is_some()).count() as u16
    }

    /// Number of currently free and enabled seats.
    #[must_use]
    pub fn free_count(&self) -> u16 {
        self.state
            .seats
            .iter()
            .filter(|s| s.enabled && s.occupant.is_none())
            .count() as u16
    }

    /// True when every enabled seat is occupied.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.free_count() == 0
    }

    /// True when zero occupants are aboard.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.occupied_count() == 0
    }

    /// Look up which seat index holds `occupant`, if any.
    #[must_use]
    pub fn seat_of(&self, occupant: OccupantId) -> Option<u16> {
        self.state
            .seats
            .iter()
            .position(|s| s.occupant == Some(occupant))
            .map(|i| i as u16)
    }

    /// Look up who occupies `seat`, if anyone.
    #[must_use]
    pub fn occupant_in(&self, seat: u16) -> Option<OccupantId> {
        self.state.seats.get(usize::from(seat)).and_then(|s| s.occupant)
    }

    /// Compute the deterministic hash of the full carrier state (including config fingerprint,
    /// seats, mount states and ejectees).
    #[must_use]
    pub fn state_hash(&self) -> u64 {
        let mut mix = Mix::new(u64::from_le_bytes(*b"RGSEAT01"));
        self.state.hash_into(&mut mix);
        mix.finish()
    }

    /// Step the carrier's attached [`ModeMachine`] (ADR-14258) for one tick and then step this
    /// [`SeatCarrier`] with the resulting [`ModeReport`] and [`ModeEvent`]s.
    ///
    /// Calls `pre_step` when the program's apply point is `BeforeStep` and `post_step` when
    /// `AfterStep`, ensuring the mode machine acts exactly once per tick before seat gates and
    /// auto-unload evaluate. Any `mode_report` / `mode_events` fields in `input` are replaced by
    /// the freshly stepped machine's report and events.
    ///
    /// # Errors
    ///
    /// Propagates any [`SeatError`] from [`Self::step`].
    pub fn step_with_mode_machine<M, W, SH, MH, MB, MO>(
        &mut self,
        driver: &mut ModeDriver<'_, MB, MO>,
        math: &M,
        world: &W,
        hooks: &mut StepHooks<'_, SH, MH>,
        input: &SeatStepInput<'_>,
        seat_events_out: &mut Vec<SeatEvent>,
    ) -> Result<SeatStepReport, SeatError>
    where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
        MH: MountHooks + ?Sized,
        MB: ModeBody,
        MO: ModeHooks,
    {
        let start_mode_events = driver.events.len();
        match driver.machine.program().def().apply_point {
            ApplyPoint::BeforeStep => {
                driver.machine.pre_step(driver.body, driver.hooks, driver.events);
            }
            ApplyPoint::AfterStep => {
                driver.machine.post_step(driver.body, driver.hooks, driver.events);
            }
        }
        let report = driver.machine.report();
        let tick_mode_events = &driver.events[start_mode_events..];
        let step_input = SeatStepInput {
            pose: input.pose,
            commands: input.commands,
            seat_aims: input.seat_aims,
            eject_inputs: input.eject_inputs,
            mode_report: Some(&report),
            mode_events: tick_mode_events,
            dt: input.dt,
        };
        self.step(math, world, hooks.seat, hooks.mount, &step_input, seat_events_out)
    }

    /// Advance the carrier by one fixed tick of `input.dt` seconds.
    ///
    /// # Errors
    ///
    /// Refuses non-finite `dt <= 0`, non-finite carrier poses/velocities, non-finite command or
    /// aim inputs, or arithmetic overflow without mutating the carrier state.
    pub fn step<M, W, SH, MH>(
        &mut self,
        math: &M,
        world: &W,
        seat_hooks: &mut SH,
        mount_hooks: &mut MH,
        input: &SeatStepInput<'_>,
        events: &mut Vec<SeatEvent>,
    ) -> Result<SeatStepReport, SeatError>
    where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
        MH: MountHooks + ?Sized,
    {
        validate_step_input(input)?;

        // Snapshot before mutation only as a rollback guard if a mount hook or eject hook fails
        // mid-step; normal validation already caught bad inputs above.
        let backup = self.state.clone();
        let events_mark = events.len();

        let outcome = self.step_inner(math, world, seat_hooks, mount_hooks, input, events);
        if outcome.is_err() {
            self.state = backup;
            events.truncate(events_mark);
        }
        outcome
    }

    fn step_inner<M, W, SH, MH>(
        &mut self,
        math: &M,
        world: &W,
        seat_hooks: &mut SH,
        mount_hooks: &mut MH,
        input: &SeatStepInput<'_>,
        events: &mut Vec<SeatEvent>,
    ) -> Result<SeatStepReport, SeatError>
    where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
        MH: MountHooks + ?Sized,
    {
        self.state.tick = self.state.tick.saturating_add(1);

        let sampled = match self.config.pose_sample {
            ParentSample::BeforeStep => input.pose.before,
            ParentSample::AfterStep => input.pose.after,
        };
        let ctx = TickCtx {
            math,
            world,
            sampled,
            pose: input.pose,
            mode_report: input.mode_report,
            launched: core::cell::Cell::new(0),
        };

        // Ejectees already airborne at tick start will advance on this tick; newly launched
        // ejectees keep their exact launch pose and velocity on the launch tick and start
        // ballistic flight on the following tick. A command may clear or evict older ejectees, so
        // the new ones are counted instead of the old ones.

        // Stage 1: advance timed Boarding and Leaving slots in ascending seat order.
        if !self.state.destroyed {
            let seat_count = self.state.seats.len();
            for seat_idx in 0..seat_count {
                match self.state.seats[seat_idx].phase {
                    SeatPhase::Boarding { remaining_ticks } => {
                        if remaining_ticks <= 1 {
                            self.state.seats[seat_idx].phase = SeatPhase::Seated;
                            if let Some(occ) = self.state.seats[seat_idx].occupant {
                                events.push(SeatEvent::Boarded {
                                    seat: seat_idx as u16,
                                    occupant: occ,
                                });
                            }
                        } else {
                            self.state.seats[seat_idx].phase = SeatPhase::Boarding {
                                remaining_ticks: remaining_ticks - 1,
                            };
                        }
                    }
                    SeatPhase::Leaving { remaining_ticks } => {
                        if remaining_ticks <= 1 {
                            let ok = self.complete_leave(
                                seat_idx as u16,
                                (0, 1),
                                LeaveReason::Manual,
                                &ctx,
                                events,
                            );
                            if !ok {
                                // Exit blocked at completion: keep occupant safely seated.
                                self.state.seats[seat_idx].phase = SeatPhase::Seated;
                            }
                        } else {
                            self.state.seats[seat_idx].phase = SeatPhase::Leaving {
                                remaining_ticks: remaining_ticks - 1,
                            };
                        }
                    }
                    SeatPhase::Empty | SeatPhase::Seated => {}
                }
            }
        }

        // Stage 2: mode-machine automatic unload (e.g., APC deploy completion).
        if !self.state.destroyed
            && let Some(rule) = self.config.auto_unload
        {
            let triggered = match rule.trigger {
                AutoUnloadTrigger::OnEnterEvent => input
                    .mode_events
                    .iter()
                    .any(|ev| matches!(ev, ModeEvent::EnterState { state, .. } if *state == rule.state)),
                AutoUnloadTrigger::WhileSettled => input.mode_report.is_some_and(|r| {
                    matches!(r.phase, PhaseReport::Settled { .. }) && r.state == rule.state.0
                }),
            };
            if triggered {
                self.unload_matching(rule.roles, LeaveReason::AutoUnload, &ctx, events);
            }
        }

        // Stage 3: execute commands in deterministic input order.
        for &cmd in input.commands {
            self.apply_command(cmd, &ctx, seat_hooks, events);
        }

        // Stage 4: compute seat world poses and step articulated mounts (ADR-14257).
        let seat_count = self.state.seats.len();
        let mut seat_poses = Vec::with_capacity(seat_count);
        for seat_idx in 0..seat_count {
            let def = &self.config.seats[seat_idx];
            let anchor = compose(sampled, def.local_frame);
            if let Some(mount_settings) = &def.mount {
                let seat_u16 = seat_idx as u16;
                let occupied = self.state.seats[seat_idx].occupant.is_some();
                let aim = if occupied {
                    find_seat_aim(input.seat_aims, seat_u16)
                } else {
                    Aim::Hold
                };
                let parent_poses = ParentPoses {
                    before: compose(input.pose.before, def.local_frame),
                    after: compose(input.pose.after, def.local_frame),
                };
                let mrep = mount_settings
                    .step(
                        &mut self.state.seats[seat_idx].mount_state,
                        math,
                        mount_hooks,
                        parent_poses,
                        &aim,
                        input.dt,
                    )
                    .map_err(|_| {
                        SeatError::new(
                            "seats.mount",
                            "mount_step_failed",
                            "articulated seat mount step refused input or overflowed",
                        )
                    })?;
                seat_poses.push(SeatWorldPose {
                    seat: seat_u16,
                    anchor,
                    world: mrep.muzzle,
                    mount_report: Some(mrep),
                });
            } else {
                seat_poses.push(SeatWorldPose {
                    seat: seat_idx as u16,
                    anchor,
                    world: anchor,
                    mount_report: None,
                });
            }
        }

        // Stage 5: step previously-airborne ejectees in deterministic ejection order.
        let step_count = self.state.ejectees.len().saturating_sub(ctx.launched.get());
        let flight_params = self.config.eject_flight;
        for ej in self.state.ejectees.iter_mut().take(step_count) {
            if ej.is_landed() {
                continue;
            }
            let ein = find_eject_input(input.eject_inputs, ej.occupant);
            let rep = step_ejectee(&flight_params, math, world, seat_hooks, ej, &ein, input.dt)?;
            if rep.landed_this_tick
                && let Some(landing) = rep.landing
            {
                events.push(SeatEvent::Landed {
                    carrier_id: ej.carrier_id,
                    seat: ej.seat_index,
                    occupant: ej.occupant,
                    position: ej.position,
                    landing,
                });
            }
        }

        // Stage 6: escape hatch and final finite check.
        seat_hooks.adjust_state(&mut self.state, input.dt);
        validate_carrier_state(&self.state)?;

        let mut total_payload_mass = 0.0f32;
        let mut occupied_count = 0u16;
        let mut free_count = 0u16;
        for slot in &self.state.seats {
            if slot.occupant.is_some() {
                occupied_count += 1;
                total_payload_mass += slot.mass;
            } else if slot.enabled {
                free_count += 1;
            }
        }
        let airborne_ejectees = self.state.ejectees.iter().filter(|e| !e.is_landed()).count();
        let landed_ejectees = self.state.ejectees.len() - airborne_ejectees;

        Ok(SeatStepReport {
            tick: self.state.tick,
            seat_poses,
            total_payload_mass,
            occupied_count,
            free_count,
            airborne_ejectees,
            landed_ejectees,
        })
    }

    fn apply_command<M, W, SH>(
        &mut self,
        cmd: SeatCommand,
        ctx: &TickCtx<'_, M, W>,
        seat_hooks: &mut SH,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
    {
        match cmd {
            SeatCommand::Board { .. } => {
                self.handle_board(cmd, ctx, seat_hooks, events);
            }
            SeatCommand::Leave { occupant } => {
                self.handle_leave(occupant, ctx, seat_hooks, events);
            }
            SeatCommand::SwitchSeat {
                occupant,
                target_seat,
            } => {
                self.handle_switch_seat(occupant, target_seat, events);
            }
            SeatCommand::EjectOccupant { occupant, deliberate } => {
                if self.state.destroyed {
                    refuse(events, Some(occupant), None, SeatRefusal::CarrierDestroyed);
                    return;
                }
                if !self.gate_open(GateKind::Eject, ctx.mode_report, seat_hooks) {
                    refuse(events, Some(occupant), None, SeatRefusal::CarrierGateClosed);
                    return;
                }
                let Some(seat) = self.seat_of(occupant) else {
                    refuse(events, Some(occupant), None, SeatRefusal::NotSeated);
                    return;
                };
                self.eject_seat_with_scuttle(seat, EjectReason::Manual, deliberate, ctx, seat_hooks, events);
            }
            SeatCommand::EjectSeat { seat, deliberate } => {
                if self.state.destroyed {
                    refuse(events, None, Some(seat), SeatRefusal::CarrierDestroyed);
                    return;
                }
                if !self.gate_open(GateKind::Eject, ctx.mode_report, seat_hooks) {
                    refuse(events, None, Some(seat), SeatRefusal::CarrierGateClosed);
                    return;
                }
                if usize::from(seat) >= self.state.seats.len() {
                    refuse(events, None, Some(seat), SeatRefusal::SeatOutOfRange);
                    return;
                }
                if self.state.seats[usize::from(seat)].occupant.is_none() {
                    refuse(events, None, Some(seat), SeatRefusal::NotSeated);
                    return;
                }
                self.eject_seat_with_scuttle(seat, EjectReason::Manual, deliberate, ctx, seat_hooks, events);
            }
            SeatCommand::EjectAll { deliberate } => {
                if self.state.destroyed {
                    refuse(events, None, None, SeatRefusal::CarrierDestroyed);
                    return;
                }
                if !self.gate_open(GateKind::Eject, ctx.mode_report, seat_hooks) {
                    refuse(events, None, None, SeatRefusal::CarrierGateClosed);
                    return;
                }
                let mut scuttle_trigger: Option<(u16, OccupantId)> = None;
                let count = self.state.seats.len();
                for idx in 0..count {
                    if let Some(occ) = self.state.seats[idx].occupant {
                        let seat = idx as u16;
                        let role = self.config.seats[idx].role;
                        self.launch_eject(seat, EjectReason::Manual, ctx, events);
                        if deliberate && scuttle_trigger.is_none() && self.should_scuttle(role) {
                            scuttle_trigger = Some((seat, occ));
                        }
                    }
                }
                if let Some((seat, occ)) = scuttle_trigger {
                    events.push(SeatEvent::CarrierScuttled {
                        carrier_id: self.state.carrier_id,
                        seat,
                        occupant: occ,
                    });
                    self.destroy_carrier_inner(ctx, seat_hooks, events);
                }
            }
            SeatCommand::UnloadAll { roles } => {
                if self.state.destroyed {
                    refuse(events, None, None, SeatRefusal::CarrierDestroyed);
                    return;
                }
                if !self.gate_open(GateKind::Leave, ctx.mode_report, seat_hooks) {
                    refuse(events, None, None, SeatRefusal::CarrierGateClosed);
                    return;
                }
                self.unload_matching(roles, LeaveReason::AutoUnload, ctx, events);
            }
            SeatCommand::KillOccupant { occupant } => {
                let Some(seat) = self.seat_of(occupant) else {
                    refuse(events, Some(occupant), None, SeatRefusal::NotSeated);
                    return;
                };
                self.vacate_slot(seat);
                if self.is_empty() && !self.state.destroyed {
                    self.state.abandoned = true;
                }
                events.push(SeatEvent::OccupantKilled {
                    seat,
                    occupant,
                    reason: KillReason::External,
                });
            }
            SeatCommand::DestroyCarrier => {
                if self.state.destroyed {
                    refuse(events, None, None, SeatRefusal::CarrierDestroyed);
                    return;
                }
                self.destroy_carrier_inner(ctx, seat_hooks, events);
            }
            SeatCommand::SetSeatEnabled { seat, enabled } => {
                if let Some(slot) = self.state.seats.get_mut(usize::from(seat)) {
                    slot.enabled = enabled;
                } else {
                    refuse(events, None, Some(seat), SeatRefusal::SeatOutOfRange);
                }
            }
            SeatCommand::ClearLandedEjectees => {
                self.state.ejectees.retain(|e| !e.is_landed());
            }
        }
    }

    fn handle_board<M, W, SH>(
        &mut self,
        cmd: SeatCommand,
        ctx: &TickCtx<'_, M, W>,
        seat_hooks: &mut SH,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
    {
        let SeatCommand::Board {
            occupant,
            team,
            role_bits,
            mass,
            position,
            preferred_seat,
            preferred_role,
            allow_displace,
        } = cmd
        else {
            return;
        };
        if self.state.destroyed {
            refuse(
                events,
                Some(occupant),
                preferred_seat,
                SeatRefusal::CarrierDestroyed,
            );
            return;
        }
        if !self.gate_open(GateKind::Board, ctx.mode_report, seat_hooks) {
            refuse(
                events,
                Some(occupant),
                preferred_seat,
                SeatRefusal::CarrierGateClosed,
            );
            return;
        }
        if self.seat_of(occupant).is_some() {
            refuse(events, Some(occupant), preferred_seat, SeatRefusal::AlreadySeated);
            return;
        }
        if !self.team_allowed(team) {
            refuse(events, Some(occupant), preferred_seat, SeatRefusal::TeamMismatch);
            return;
        }

        let can_displace = allow_displace && self.config.occupied_policy != OccupiedPolicy::Refuse;

        let chosen = match preferred_seat {
            Some(seat) => {
                let idx = usize::from(seat);
                if idx >= self.state.seats.len() {
                    refuse(events, Some(occupant), Some(seat), SeatRefusal::SeatOutOfRange);
                    return;
                }
                if !self.state.seats[idx].enabled {
                    refuse(events, Some(occupant), Some(seat), SeatRefusal::SeatDisabled);
                    return;
                }
                if !role_bits_allowed(self.config.seats[idx].allowed_roles, role_bits) {
                    refuse(events, Some(occupant), Some(seat), SeatRefusal::RoleMismatch);
                    return;
                }
                let slot = &self.state.seats[idx];
                if slot.occupant.is_some() {
                    if !can_displace || slot.phase != SeatPhase::Seated {
                        refuse(events, Some(occupant), Some(seat), SeatRefusal::SeatOccupied);
                        return;
                    }
                    (seat, true)
                } else {
                    (seat, false)
                }
            }
            None => {
                let mut any_role_match = false;
                let mut any_enabled_match = false;
                let mut open_seat: Option<u16> = None;
                let mut displace_seat: Option<u16> = None;
                for (idx, (def, slot)) in self.config.seats.iter().zip(self.state.seats.iter()).enumerate() {
                    if let Some(req_role) = preferred_role
                        && def.role != req_role
                    {
                        continue;
                    }
                    if !role_bits_allowed(def.allowed_roles, role_bits) {
                        continue;
                    }
                    any_role_match = true;
                    if !slot.enabled {
                        continue;
                    }
                    any_enabled_match = true;
                    if slot.occupant.is_none() {
                        open_seat = Some(idx as u16);
                        break;
                    }
                    if can_displace && slot.phase == SeatPhase::Seated && displace_seat.is_none() {
                        displace_seat = Some(idx as u16);
                    }
                }
                if let Some(s) = open_seat {
                    (s, false)
                } else if let Some(s) = displace_seat {
                    (s, true)
                } else if !any_role_match {
                    refuse(events, Some(occupant), None, SeatRefusal::RoleMismatch);
                    return;
                } else if !any_enabled_match {
                    refuse(events, Some(occupant), None, SeatRefusal::SeatDisabled);
                    return;
                } else {
                    refuse(events, Some(occupant), None, SeatRefusal::CarrierFull);
                    return;
                }
            }
        };

        let (seat, needs_displace) = chosen;
        let idx = usize::from(seat);

        if !self.in_board_range(idx, position, ctx.sampled) {
            refuse(events, Some(occupant), Some(seat), SeatRefusal::OutOfRange);
            return;
        }
        if !seat_hooks.allow_board(self.state.carrier_id, seat, occupant, team) {
            refuse(events, Some(occupant), Some(seat), SeatRefusal::BlockedByHook);
            return;
        }

        if needs_displace {
            match self.config.occupied_policy {
                OccupiedPolicy::Refuse => {
                    refuse(events, Some(occupant), Some(seat), SeatRefusal::SeatOccupied);
                    return;
                }
                OccupiedPolicy::DisplaceEject => {
                    self.launch_eject(seat, EjectReason::Displaced, ctx, events);
                }
                OccupiedPolicy::DisplaceLeave => {
                    let ok = self.complete_leave(seat, (0, 1), LeaveReason::Displaced, ctx, events);
                    if !ok {
                        return;
                    }
                }
            }
        }

        if matches!(self.config.team_rule, TeamRule::SameOrNeutral)
            && (self.is_empty() || self.state.team == 0)
        {
            self.state.team = team;
        }
        self.state.abandoned = false;

        let seat_def = &self.config.seats[idx];
        let assigned_mass = if mass > 0.0 {
            mass
        } else {
            seat_def.default_occupant_mass
        };
        let board_ticks = seat_def.board_ticks;
        let slot = &mut self.state.seats[idx];
        slot.occupant = Some(occupant);
        slot.team = team;
        slot.role_bits = role_bits;
        slot.mass = assigned_mass;
        if board_ticks == 0 {
            slot.phase = SeatPhase::Seated;
            events.push(SeatEvent::Boarded { seat, occupant });
        } else {
            slot.phase = SeatPhase::Boarding {
                remaining_ticks: board_ticks,
            };
            events.push(SeatEvent::BoardStarted {
                seat,
                occupant,
                ticks: board_ticks,
            });
        }
    }

    fn handle_leave<M, W, SH>(
        &mut self,
        occupant: OccupantId,
        ctx: &TickCtx<'_, M, W>,
        seat_hooks: &mut SH,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
    {
        if self.state.destroyed {
            refuse(events, Some(occupant), None, SeatRefusal::CarrierDestroyed);
            return;
        }
        let Some(seat) = self.seat_of(occupant) else {
            refuse(events, Some(occupant), None, SeatRefusal::NotSeated);
            return;
        };
        let idx = usize::from(seat);
        if self.state.seats[idx].phase != SeatPhase::Seated {
            refuse(events, Some(occupant), Some(seat), SeatRefusal::SeatBusy);
            return;
        }
        if !self.gate_open(GateKind::Leave, ctx.mode_report, seat_hooks) {
            refuse(events, Some(occupant), Some(seat), SeatRefusal::CarrierGateClosed);
            return;
        }

        let profile = self.leave_profile_for(idx);
        let anchor = compose(ctx.sampled, self.config.seats[idx].local_frame);
        match profile.altitude_rule {
            LeaveAltitudeRule::AlwaysLeave => {}
            LeaveAltitudeRule::ConvertToEjectAbove { max_height } => {
                let too_high = match ctx.world.sample_floor(anchor.p.x, anchor.p.y, anchor.p.z) {
                    Some(floor) => (anchor.p.y - floor.y) > max_height,
                    None => true,
                };
                if too_high {
                    self.launch_eject(seat, EjectReason::HighAltitudeLeave, ctx, events);
                    return;
                }
            }
            LeaveAltitudeRule::RefuseAbove { max_height } => {
                let too_high = match ctx.world.sample_floor(anchor.p.x, anchor.p.y, anchor.p.z) {
                    Some(floor) => (anchor.p.y - floor.y) > max_height,
                    None => true,
                };
                if too_high {
                    refuse(
                        events,
                        Some(occupant),
                        Some(seat),
                        SeatRefusal::ExitAltitudeRefused,
                    );
                    return;
                }
            }
        }

        let leave_ticks = self.config.seats[idx].leave_ticks;
        if leave_ticks == 0 {
            let _ = self.complete_leave(seat, (0, 1), LeaveReason::Manual, ctx, events);
        } else {
            self.state.seats[idx].phase = SeatPhase::Leaving {
                remaining_ticks: leave_ticks,
            };
            events.push(SeatEvent::LeaveStarted {
                seat,
                occupant,
                ticks: leave_ticks,
            });
        }
    }

    fn handle_switch_seat(&mut self, occupant: OccupantId, target_seat: u16, events: &mut Vec<SeatEvent>) {
        if self.state.destroyed {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::CarrierDestroyed,
            );
            return;
        }
        let Some(from_seat) = self.seat_of(occupant) else {
            refuse(events, Some(occupant), Some(target_seat), SeatRefusal::NotSeated);
            return;
        };
        let from_idx = usize::from(from_seat);
        let to_idx = usize::from(target_seat);
        if to_idx >= self.state.seats.len() {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::SeatOutOfRange,
            );
            return;
        }
        if self.state.seats[from_idx].phase != SeatPhase::Seated {
            refuse(events, Some(occupant), Some(from_seat), SeatRefusal::SeatBusy);
            return;
        }
        if !self.config.seats[from_idx].can_switch_from || !self.config.seats[to_idx].can_switch_to {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::SwitchNotAllowed,
            );
            return;
        }
        if !self.state.seats[to_idx].enabled {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::SeatDisabled,
            );
            return;
        }
        if from_idx == to_idx || self.state.seats[to_idx].occupant.is_some() {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::SeatOccupied,
            );
            return;
        }
        let role_bits = self.state.seats[from_idx].role_bits;
        if !role_bits_allowed(self.config.seats[to_idx].allowed_roles, role_bits) {
            refuse(
                events,
                Some(occupant),
                Some(target_seat),
                SeatRefusal::RoleMismatch,
            );
            return;
        }

        let team = self.state.seats[from_idx].team;
        let mass = self.state.seats[from_idx].mass;
        self.vacate_slot(from_seat);
        let dst = &mut self.state.seats[to_idx];
        dst.occupant = Some(occupant);
        dst.team = team;
        dst.role_bits = role_bits;
        dst.mass = mass;
        dst.phase = SeatPhase::Seated;

        events.push(SeatEvent::SwitchedSeat {
            occupant,
            from_seat,
            to_seat: target_seat,
        });
    }

    fn unload_matching<M, W>(
        &mut self,
        roles: AutoUnloadRoles,
        reason: LeaveReason,
        ctx: &TickCtx<'_, M, W>,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
    {
        let mut eligible = Vec::new();
        for (idx, (def, slot)) in self.config.seats.iter().zip(self.state.seats.iter()).enumerate() {
            if slot.occupant.is_some() && slot.phase == SeatPhase::Seated && roles.matches(def.role) {
                eligible.push(idx as u16);
            }
        }
        let total = eligible.len() as u32;
        for (i, seat) in eligible.into_iter().enumerate() {
            let _ = self.complete_leave(seat, (i as u32, total), reason, ctx, events);
        }
    }

    fn complete_leave<M, W>(
        &mut self,
        seat: u16,
        batch: (u32, u32),
        reason: LeaveReason,
        ctx: &TickCtx<'_, M, W>,
        events: &mut Vec<SeatEvent>,
    ) -> bool
    where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
    {
        let (batch_index, batch_total) = batch;
        let idx = usize::from(seat);
        let Some(occupant) = self.state.seats[idx].occupant else {
            return false;
        };
        let profile = self.leave_profile_for(idx).clone();
        let seat_world = self.seat_world_transform(idx, ctx.math, ctx.sampled);
        let anchor = compose(ctx.sampled, self.config.seats[idx].local_frame);

        let mut exit_pos = match &profile.placement {
            ExitPlacement::SeatOffset { local_offset } => {
                compose(anchor, Transform::new(*local_offset, Quaternion::IDENTITY)).p
            }
            ExitPlacement::CarrierOffset { local_offset } => {
                let rotated = ctx.sampled.q.rotate(*local_offset);
                Vec3::new(
                    ctx.sampled.p.x + rotated.x,
                    ctx.sampled.p.y + rotated.y,
                    ctx.sampled.p.z + rotated.z,
                )
            }
            ExitPlacement::FormationRow {
                behind_offset,
                spacing,
                up_offset,
            } => {
                let across = (batch_index as f32 - (batch_total.saturating_sub(1) as f32) * 0.5) * *spacing;
                let behind = -(self.config.carrier_radius + *behind_offset);
                let fwd = normalize_or(ctx.math, profile.forward_local, Vec3::new(0.0, 0.0, -1.0));
                let right = normalize_or(ctx.math, profile.right_local, Vec3::X);
                let local = Vec3::new(
                    fwd.x * behind + right.x * across,
                    fwd.y * behind + right.y * across + *up_offset,
                    fwd.z * behind + right.z * across,
                );
                let world_off = ctx.sampled.q.rotate(local);
                Vec3::new(
                    ctx.sampled.p.x + world_off.x,
                    ctx.sampled.p.y + world_off.y,
                    ctx.sampled.p.z + world_off.z,
                )
            }
            ExitPlacement::CandidateOffsets {
                offsets,
                occupant_radius,
            } => {
                let mut found = None;
                for &off in offsets {
                    let rotated = ctx.sampled.q.rotate(off);
                    let cand = Vec3::new(
                        ctx.sampled.p.x + rotated.x,
                        ctx.sampled.p.y + rotated.y,
                        ctx.sampled.p.z + rotated.z,
                    );
                    if ctx.world.is_exit_clear(ctx.sampled.p, cand, *occupant_radius) {
                        found = Some(cand);
                        break;
                    }
                }
                let Some(pos) = found else {
                    refuse(events, Some(occupant), Some(seat), SeatRefusal::ExitBlocked);
                    return false;
                };
                pos
            }
        };

        if profile.snap_to_floor
            && let Some(floor) = ctx.world.sample_floor(exit_pos.x, exit_pos.y, exit_pos.z)
            && floor.y.is_finite()
        {
            exit_pos.y = floor.y;
        }

        let v_base = inherited_velocity(
            profile.inherit_velocity,
            ctx.pose.linear_velocity,
            ctx.pose.angular_velocity,
            ctx.sampled.p,
            exit_pos,
        );
        let fwd_w = normalize_or(
            ctx.math,
            ctx.sampled.q.rotate(profile.forward_local),
            Vec3::new(0.0, 0.0, -1.0),
        );
        let right_w = normalize_or(ctx.math, ctx.sampled.q.rotate(profile.right_local), Vec3::X);
        let mut exit_vel = Vec3::new(
            v_base.x + fwd_w.x * profile.forward_speed + right_w.x * profile.lateral_speed,
            v_base.y
                + profile.pop_up_speed
                + fwd_w.y * profile.forward_speed
                + right_w.y * profile.lateral_speed,
            v_base.z + fwd_w.z * profile.forward_speed + right_w.z * profile.lateral_speed,
        );

        if profile.constrain_roof {
            ctx.world
                .constrain_roof(ctx.sampled.p, &mut exit_pos, &mut exit_vel);
        }

        let exit_rot = resolve_orientation(
            ctx.math,
            profile.orientation,
            ctx.sampled.q,
            seat_world.q,
            profile.forward_local,
        );

        self.vacate_slot(seat);
        if self.is_empty() && !self.state.destroyed {
            self.state.abandoned = true;
        }
        events.push(SeatEvent::Left {
            seat,
            occupant,
            position: exit_pos,
            rotation: exit_rot,
            velocity: exit_vel,
            reason,
        });
        true
    }

    fn eject_seat_with_scuttle<M, W, SH>(
        &mut self,
        seat: u16,
        reason: EjectReason,
        deliberate: bool,
        ctx: &TickCtx<'_, M, W>,
        seat_hooks: &mut SH,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
    {
        let idx = usize::from(seat);
        let Some(occupant) = self.state.seats[idx].occupant else {
            return;
        };
        let role = self.config.seats[idx].role;
        self.launch_eject(seat, reason, ctx, events);
        if deliberate && self.should_scuttle(role) {
            events.push(SeatEvent::CarrierScuttled {
                carrier_id: self.state.carrier_id,
                seat,
                occupant,
            });
            self.destroy_carrier_inner(ctx, seat_hooks, events);
        }
    }

    fn should_scuttle(&self, ejected_role: SeatRole) -> bool {
        match self.config.deliberate_eject_effect {
            DeliberateEjectEffect::KeepCarrier => false,
            DeliberateEjectEffect::DestroyCarrier { scope } => match scope {
                DeliberateEjectScope::AnySeat => true,
                DeliberateEjectScope::PilotSeat => matches!(ejected_role, SeatRole::Pilot),
                DeliberateEjectScope::LastOccupant => self.is_empty(),
            },
        }
    }

    fn launch_eject<M, W>(
        &mut self,
        seat: u16,
        reason: EjectReason,
        ctx: &TickCtx<'_, M, W>,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
    {
        let idx = usize::from(seat);
        let Some(occupant) = self.state.seats[idx].occupant else {
            return;
        };
        let profile = self.eject_profile_for(idx);
        let anchor = compose(ctx.sampled, self.config.seats[idx].local_frame);
        let seat_world = self.seat_world_transform(idx, ctx.math, ctx.sampled);

        let mut origin = match profile.origin {
            EjectOrigin::SeatAnchor { up_offset, up_axis } => {
                let up = resolve_up(ctx.math, up_axis, ctx.sampled.q, seat_world.q);
                Vec3::new(
                    anchor.p.x + up.x * up_offset,
                    anchor.p.y + up.y * up_offset,
                    anchor.p.z + up.z * up_offset,
                )
            }
            EjectOrigin::CarrierOrigin { up_offset, up_axis } => {
                let up = resolve_up(ctx.math, up_axis, ctx.sampled.q, seat_world.q);
                Vec3::new(
                    ctx.sampled.p.x + up.x * up_offset,
                    ctx.sampled.p.y + up.y * up_offset,
                    ctx.sampled.p.z + up.z * up_offset,
                )
            }
            EjectOrigin::LocalOffset(local) => {
                let rotated = ctx.sampled.q.rotate(local);
                Vec3::new(
                    ctx.sampled.p.x + rotated.x,
                    ctx.sampled.p.y + rotated.y,
                    ctx.sampled.p.z + rotated.z,
                )
            }
        };

        let v_base = inherited_velocity(
            profile.inherit_velocity,
            ctx.pose.linear_velocity,
            ctx.pose.angular_velocity,
            ctx.sampled.p,
            origin,
        );
        let launch_up = resolve_up(ctx.math, profile.launch_axis, ctx.sampled.q, seat_world.q);
        let fwd_w = normalize_or(
            ctx.math,
            ctx.sampled.q.rotate(profile.forward_local),
            Vec3::new(0.0, 0.0, -1.0),
        );
        let right_w = normalize_or(ctx.math, ctx.sampled.q.rotate(profile.right_local), Vec3::X);

        let mut velocity = Vec3::new(
            v_base.x
                + launch_up.x * profile.up_speed
                + fwd_w.x * profile.forward_speed
                + right_w.x * profile.lateral_speed,
            v_base.y
                + launch_up.y * profile.up_speed
                + fwd_w.y * profile.forward_speed
                + right_w.y * profile.lateral_speed,
            v_base.z
                + launch_up.z * profile.up_speed
                + fwd_w.z * profile.forward_speed
                + right_w.z * profile.lateral_speed,
        );

        if profile.constrain_roof {
            ctx.world
                .constrain_roof(ctx.sampled.p, &mut origin, &mut velocity);
        }

        let rotation = resolve_orientation(
            ctx.math,
            profile.orientation,
            ctx.sampled.q,
            seat_world.q,
            profile.forward_local,
        );

        self.vacate_slot(seat);
        if self.is_empty() && !self.state.destroyed {
            self.state.abandoned = true;
        }

        let body = EjectedBody {
            occupant,
            carrier_id: self.state.carrier_id,
            seat_index: seat,
            position: origin,
            velocity,
            rotation,
            airborne_ticks: 0,
            peak_y: origin.y,
            phase: EjecteePhase::Airborne,
        };
        push_ejectee_bounded(&mut self.state.ejectees, body);
        ctx.launched.set(ctx.launched.get() + 1);

        events.push(SeatEvent::Ejected {
            seat,
            occupant,
            position: origin,
            rotation,
            velocity,
            reason,
        });
    }

    fn destroy_carrier_inner<M, W, SH>(
        &mut self,
        ctx: &TickCtx<'_, M, W>,
        seat_hooks: &mut SH,
        events: &mut Vec<SeatEvent>,
    ) where
        M: DetMath + ?Sized,
        W: SeatWorld + ?Sized,
        SH: SeatHooks + ?Sized,
    {
        self.state.destroyed = true;
        self.state.abandoned = false;

        // Gather occupants to resolve in deterministic ascending seat index order.
        let mut actions: Vec<(u16, OccupantId, DestroyedSeatAction)> = Vec::new();
        for (idx, (def, slot)) in self.config.seats.iter().zip(self.state.seats.iter()).enumerate() {
            let Some(occ) = slot.occupant else {
                continue;
            };
            let seat = idx as u16;
            let action = match self.config.destroyed_policy {
                CarrierDestroyedPolicy::EjectAll => DestroyedSeatAction::Eject,
                CarrierDestroyedPolicy::KillAll => DestroyedSeatAction::Kill,
                CarrierDestroyedPolicy::ByRole {
                    pilot,
                    gunner,
                    passenger,
                    commander,
                    custom,
                } => match def.role {
                    SeatRole::Pilot => pilot,
                    SeatRole::Gunner => gunner,
                    SeatRole::Passenger => passenger,
                    SeatRole::Commander => commander,
                    SeatRole::Custom(_) => custom,
                },
                CarrierDestroyedPolicy::Hook(h) => {
                    seat_hooks.on_carrier_destroyed(h, self.state.carrier_id, seat, def.role, occ)
                }
            };
            actions.push((seat, occ, action));
        }

        let leave_total = actions
            .iter()
            .filter(|(_, _, a)| *a == DestroyedSeatAction::Leave)
            .count() as u32;
        let mut leave_idx = 0u32;

        for (seat, occ, action) in actions {
            match action {
                DestroyedSeatAction::Eject => {
                    self.launch_eject(seat, EjectReason::CarrierDestroyed, ctx, events);
                }
                DestroyedSeatAction::Leave => {
                    let ok = self.complete_leave(
                        seat,
                        (leave_idx, leave_total),
                        LeaveReason::CarrierDestroyed,
                        ctx,
                        events,
                    );
                    leave_idx += 1;
                    if !ok {
                        // A destroyed carrier cannot keep a blocked occupant inside: fall back to eject.
                        self.launch_eject(seat, EjectReason::CarrierDestroyed, ctx, events);
                    }
                }
                DestroyedSeatAction::Kill => {
                    self.vacate_slot(seat);
                    events.push(SeatEvent::OccupantKilled {
                        seat,
                        occupant: occ,
                        reason: KillReason::CarrierDestroyed,
                    });
                }
            }
        }

        events.push(SeatEvent::CarrierDestroyed {
            carrier_id: self.state.carrier_id,
        });
    }

    fn vacate_slot(&mut self, seat: u16) {
        if let Some(slot) = self.state.seats.get_mut(usize::from(seat)) {
            slot.occupant = None;
            slot.team = 0;
            slot.role_bits = 0;
            slot.mass = 0.0;
            slot.phase = SeatPhase::Empty;
        }
    }

    fn team_allowed(&self, team: u16) -> bool {
        match self.config.team_rule {
            TeamRule::Any => true,
            TeamRule::SameOrNeutral => self.is_empty() || self.state.team == 0 || self.state.team == team,
            TeamRule::SameAsCarrierOnly => self.state.team == team,
        }
    }

    fn gate_open<SH: SeatHooks + ?Sized>(
        &self,
        kind: GateKind,
        mode_report: Option<&ModeReport>,
        hooks: &mut SH,
    ) -> bool {
        let gate = match kind {
            GateKind::Board => &self.config.board_gate,
            GateKind::Leave => &self.config.leave_gate,
            GateKind::Eject => &self.config.eject_gate,
        };
        eval_mode_gate(gate, kind, mode_report, hooks)
    }

    fn in_board_range(&self, seat_idx: usize, occupant_pos: Vec3, sampled: Transform) -> bool {
        let rule = self.config.seats[seat_idx]
            .range_override
            .unwrap_or(self.config.default_range);
        match rule {
            RangeRule::Unlimited => true,
            RangeRule::Within {
                distance,
                add_carrier_radius,
                origin,
            } => {
                let ref_pos = match origin {
                    RangeOrigin::Carrier => sampled.p,
                    RangeOrigin::Seat => compose(sampled, self.config.seats[seat_idx].local_frame).p,
                };
                let reach = if add_carrier_radius {
                    distance + self.config.carrier_radius
                } else {
                    distance
                };
                let dx = ref_pos.x - occupant_pos.x;
                let dy = ref_pos.y - occupant_pos.y;
                let dz = ref_pos.z - occupant_pos.z;
                let dist_sq = (dx * dx + dy * dy) + dz * dz;
                dist_sq <= reach * reach
            }
        }
    }

    fn leave_profile_for(&self, seat_idx: usize) -> &LeaveProfile {
        self.config.seats[seat_idx]
            .leave_profile
            .as_ref()
            .unwrap_or(&self.config.default_leave)
    }

    fn eject_profile_for(&self, seat_idx: usize) -> EjectProfile {
        self.config.seats[seat_idx]
            .eject_profile
            .unwrap_or(self.config.default_eject)
    }

    fn seat_world_transform<M: DetMath + ?Sized>(
        &self,
        seat_idx: usize,
        math: &M,
        sampled: Transform,
    ) -> Transform {
        let def = &self.config.seats[seat_idx];
        let anchor = compose(sampled, def.local_frame);
        match &def.mount {
            Some(m) => {
                let st = self.state.seats[seat_idx].mount_state;
                m.muzzle(math, anchor, st.yaw, st.pitch)
            }
            None => anchor,
        }
    }
}

fn eval_mode_gate<SH: SeatHooks + ?Sized>(
    gate: &ModeGate,
    kind: GateKind,
    mode_report: Option<&ModeReport>,
    hooks: &mut SH,
) -> bool {
    match gate {
        ModeGate::Always => true,
        ModeGate::SettledIn(states) => mode_report.is_some_and(|r| {
            matches!(r.phase, PhaseReport::Settled { .. }) && states.iter().any(|s| s.0 == r.state)
        }),
        ModeGate::InStatesAllowMoving { states, min_elapsed } => mode_report.is_some_and(|r| match r.phase {
            PhaseReport::Settled { .. } => states.iter().any(|s| s.0 == r.state),
            PhaseReport::Moving {
                to,
                elapsed,
                direction,
                ..
            } => {
                direction == Direction::Forward && elapsed >= *min_elapsed && states.iter().any(|s| s.0 == to)
            }
        }),
        ModeGate::NotMoving => mode_report.is_some_and(|r| matches!(r.phase, PhaseReport::Settled { .. })),
        ModeGate::Hook(h) => hooks.allow_gate(*h, kind, mode_report),
    }
}

fn role_bits_allowed(allowed: Option<u32>, role_bits: u32) -> bool {
    match allowed {
        None => true,
        Some(mask) => (mask & role_bits) != 0,
    }
}

fn inherited_velocity(
    rule: VelocityInheritance,
    linear: Vec3,
    angular: Vec3,
    carrier_pos: Vec3,
    point: Vec3,
) -> Vec3 {
    match rule {
        VelocityInheritance::None => Vec3::ZERO,
        VelocityInheritance::CarrierLinear => linear,
        VelocityInheritance::RigidPoint => {
            let r = Vec3::new(
                point.x - carrier_pos.x,
                point.y - carrier_pos.y,
                point.z - carrier_pos.z,
            );
            let rot_v = angular.cross(r);
            Vec3::new(linear.x + rot_v.x, linear.y + rot_v.y, linear.z + rot_v.z)
        }
        VelocityInheritance::ScaledLinear { factor } => linear.scale(factor),
    }
}

fn resolve_up<M: DetMath + ?Sized>(
    math: &M,
    axis: UpAxis,
    carrier_q: Quaternion,
    seat_q: Quaternion,
) -> Vec3 {
    match axis {
        UpAxis::WorldUp => Vec3::Y,
        UpAxis::CarrierUp => normalize_or(math, carrier_q.rotate(Vec3::Y), Vec3::Y),
        UpAxis::SeatUp => normalize_or(math, seat_q.rotate(Vec3::Y), Vec3::Y),
    }
}

fn resolve_orientation<M: DetMath + ?Sized>(
    math: &M,
    rule: ExitOrientation,
    carrier_q: Quaternion,
    seat_q: Quaternion,
    forward_local: Vec3,
) -> Quaternion {
    match rule {
        ExitOrientation::MatchCarrier => carrier_q,
        ExitOrientation::MatchSeat => seat_q,
        ExitOrientation::UprightFromCarrierForward => {
            let world_fwd = carrier_q.rotate(forward_local);
            upright_from_forward(math, world_fwd)
        }
    }
}

fn push_ejectee_bounded(list: &mut Vec<EjectedBody>, body: EjectedBody) {
    if list.len() >= MAX_EJECTEES_PER_CARRIER {
        if let Some(pos) = list.iter().position(EjectedBody::is_landed) {
            list.remove(pos);
        } else {
            list.remove(0);
        }
    }
    list.push(body);
}

fn find_seat_aim(aims: &[(u16, Aim)], seat: u16) -> Aim {
    let mut result = Aim::Hold;
    for &(s, aim) in aims {
        if s == seat {
            result = aim;
        }
    }
    result
}

fn find_eject_input(inputs: &[(OccupantId, EjectInput)], occupant: OccupantId) -> EjectInput {
    let mut result = EjectInput::default();
    for &(occ, inp) in inputs {
        if occ == occupant {
            result = inp;
        }
    }
    result
}

fn refuse(events: &mut Vec<SeatEvent>, occupant: Option<OccupantId>, seat: Option<u16>, reason: SeatRefusal) {
    events.push(SeatEvent::Refused {
        occupant,
        seat,
        reason,
    });
}

fn validate_step_input(input: &SeatStepInput<'_>) -> Result<(), SeatError> {
    check(
        input.dt.is_finite() && input.dt > 0.0,
        "dt",
        "bad_dt",
        "dt must be finite and > 0",
    )?;
    check(
        finite_transform(input.pose.before)
            && finite_transform(input.pose.after)
            && finite_vec(input.pose.linear_velocity)
            && finite_vec(input.pose.angular_velocity),
        "pose",
        "bad_pose",
        "carrier pose and velocities must be finite",
    )?;
    for &cmd in input.commands {
        if let SeatCommand::Board { mass, position, .. } = cmd {
            check(
                mass.is_finite() && mass >= 0.0,
                "commands.board.mass",
                "bad_mass",
                "board mass must be finite and >= 0",
            )?;
            check(
                finite_vec(position),
                "commands.board.position",
                "bad_position",
                "board position must be finite",
            )?;
        }
    }
    for &(_, aim) in input.seat_aims {
        match aim {
            Aim::Hold => {}
            Aim::Angles { yaw, pitch } => {
                check(
                    yaw.is_finite() && pitch.is_finite(),
                    "seat_aims.angles",
                    "bad_aim",
                    "seat aim angles must be finite",
                )?;
            }
            Aim::Point(t) => {
                check(
                    finite_vec(t.position) && finite_vec(t.velocity) && finite_vec(t.acceleration),
                    "seat_aims.point",
                    "bad_aim",
                    "seat aim target must be finite",
                )?;
            }
        }
    }
    for &(_, inp) in input.eject_inputs {
        check(
            inp.wish_forward.is_finite()
                && inp.wish_right.is_finite()
                && inp.heading_yaw.is_none_or(f32::is_finite),
            "eject_inputs",
            "bad_input",
            "eject input fields must be finite",
        )?;
    }
    Ok(())
}

pub(crate) fn validate_carrier_state(state: &SeatCarrierState) -> Result<(), SeatError> {
    for slot in &state.seats {
        check(
            slot.mass.is_finite() && slot.mass >= 0.0,
            "state.seats.mass",
            "bad_state",
            "seat mass must be finite and >= 0",
        )?;
        let ms = slot.mount_state;
        let mount_ok = ms.yaw.is_finite()
            && ms.pitch.is_finite()
            && ms.yaw_rate.is_finite()
            && ms.pitch_rate.is_finite()
            && ms.target_yaw.is_finite()
            && ms.target_pitch.is_finite()
            && finite_vec(ms.last_frame_q.v)
            && ms.last_frame_q.s.is_finite();
        check(
            mount_ok,
            "state.seats.mount_state",
            "bad_state",
            "seat mount state holds a non-finite field",
        )?;
        match (slot.occupant, slot.phase) {
            (None, SeatPhase::Empty) => {}
            (Some(_), SeatPhase::Seated) => {}
            (Some(_), SeatPhase::Boarding { remaining_ticks } | SeatPhase::Leaving { remaining_ticks })
                if remaining_ticks >= 1 => {}
            _ => {
                return Err(SeatError::new(
                    "state.seats.phase",
                    "bad_state",
                    "seat occupant and phase are inconsistent",
                ));
            }
        }
    }
    for ej in &state.ejectees {
        check(
            finite_vec(ej.position)
                && finite_vec(ej.velocity)
                && finite_vec(ej.rotation.v)
                && ej.rotation.s.is_finite()
                && ej.peak_y.is_finite(),
            "state.ejectees",
            "bad_state",
            "ejectee holds a non-finite field",
        )?;
        if let EjecteePhase::Landed(info) = ej.phase {
            check(
                info.impact_speed.is_finite()
                    && info.impact_speed >= 0.0
                    && info.damage.is_finite()
                    && info.damage >= 0.0
                    && info.floor_height.is_finite()
                    && finite_vec(info.floor_normal),
                "state.ejectees.landing",
                "bad_state",
                "ejectee landing info holds a non-finite or negative field",
            )?;
        }
    }
    Ok(())
}

/// Evaluate `sample_floor` helper for callers checking if an ejected body's floor is walkable.
#[must_use]
pub fn is_landing_surface_walkable(sample: &FloorSample, min_normal_y: f32) -> bool {
    let n = sample.normal;
    n[0].is_finite() && n[1].is_finite() && n[2].is_finite() && det_min(n[1], 1.0) >= min_normal_y
}

/// Helper checking whether a [`ModeGate`] would be open under `mode_report` (using [`NoSeatHooks`]).
#[must_use]
pub fn mode_gate_is_open(gate: &ModeGate, kind: GateKind, mode_report: Option<&ModeReport>) -> bool {
    let mut hooks = NoSeatHooks;
    eval_mode_gate(gate, kind, mode_report, &mut hooks)
}

/// Convenience check whether a mode state id is open under a [`ModeGate`].
#[must_use]
pub fn state_id_in_gate(gate: &ModeGate, state: StateId) -> bool {
    match gate {
        ModeGate::Always | ModeGate::NotMoving => true,
        ModeGate::SettledIn(list) | ModeGate::InStatesAllowMoving { states: list, .. } => {
            list.contains(&state)
        }
        ModeGate::Hook(_) => false,
    }
}
