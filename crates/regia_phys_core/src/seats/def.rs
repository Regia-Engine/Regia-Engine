// SPDX-License-Identifier: MPL-2.0
//! Definitions, validation and mode-program helpers for deterministic vehicle seats (ADR-15582).

use core::fmt;

use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3};
use crate::modes::{
    ApplyPoint, ColliderSetId, InterruptRule, Interrupts, MachineDef, MassBlend, MassProps, OverlapRule,
    RefusedMidRule, StateDef, StateId, SwitchAt, TransitionDef,
};
use crate::mount::{MountSettings, ParentSample};

use super::eject::EjectFlightParams;

/// Maximum seats a single carrier configuration accepts.
pub const MAX_SEATS_PER_CARRIER: usize = 256;

/// Maximum tracked ejectees stored on one carrier state (caps untrusted snapshot decode).
pub const MAX_EJECTEES_PER_CARRIER: usize = 512;

/// Maximum candidate local offsets tested by [`ExitPlacement::CandidateOffsets`].
pub const MAX_CANDIDATE_EXITS: usize = 16;

/// Maximum mode states listed in one [`ModeGate`].
pub const MAX_GATE_STATES: usize = 32;

/// Default occupant mass contribution in kilograms when a seat or request uses the default.
pub const DEFAULT_OCCUPANT_MASS: f32 = 80.0;

/// Default boarding distance in meters for [`RangeRule::default`].
pub const DEFAULT_ENTER_RANGE: f32 = 4.0;

/// Default carrier forward axis in body space (`-Z`, matching `regia_phys_core::mount`).
pub const DEFAULT_FORWARD_LOCAL: Vec3 = Vec3::new(0.0, 0.0, -1.0);

/// Default carrier right axis in body space (`+X`, matching `regia_phys_core::mount`).
pub const DEFAULT_RIGHT_LOCAL: Vec3 = Vec3::new(1.0, 0.0, 0.0);

/// Stable simulation identifier of an occupant (pilot, gunner or passenger).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OccupantId(pub u64);

impl StateHash for OccupantId {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.0);
    }
}

/// Stable simulation identifier of a seat carrier (APC, transport, combat craft).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CarrierId(pub u64);

impl StateHash for CarrierId {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.0);
    }
}

/// Functional role of a seat on a carrier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SeatRole {
    /// Primary operator / cockpit seat.
    #[default]
    Pilot,
    /// Weapon station seat, often paired with an articulated [`MountSettings`].
    Gunner,
    /// Troop or passenger bay seat.
    Passenger,
    /// Commander or observer seat.
    Commander,
    /// Game-defined role slot (`0..=65535`).
    Custom(u16),
}

impl SeatRole {
    /// Single-bit role flag for [`AutoUnloadRoles::RoleMask`] and `allowed_roles` filters.
    ///
    /// Built-in roles map to bits `0..=3`. `Custom(k)` maps to bit `4 + (k % 28)`.
    #[must_use]
    pub const fn mask_bit(self) -> u32 {
        match self {
            Self::Pilot => 1 << 0,
            Self::Gunner => 1 << 1,
            Self::Passenger => 1 << 2,
            Self::Commander => 1 << 3,
            Self::Custom(k) => 1u32 << (4 + (k as u32 % 28)),
        }
    }
}

impl StateHash for SeatRole {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Pilot => mix.u64(0),
            Self::Gunner => mix.u64(1),
            Self::Passenger => mix.u64(2),
            Self::Commander => mix.u64(3),
            Self::Custom(k) => {
                mix.u64(4);
                mix.u64(u64::from(k));
            }
        }
    }
}

/// Why a seat configuration, state restore or step input was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatError {
    /// Path to the invalid field (for example `"seats[0].local_frame"` or `"dt"`).
    pub field: &'static str,
    /// Stable lowercase ASCII error code.
    pub code: &'static str,
    /// Human-readable description of the failure.
    pub problem: &'static str,
}

impl SeatError {
    /// Construct a new error.
    #[must_use]
    pub const fn new(field: &'static str, code: &'static str, problem: &'static str) -> Self {
        Self { field, code, problem }
    }
}

impl fmt::Display for SeatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.field, self.code, self.problem)
    }
}

impl std::error::Error for SeatError {}

pub(crate) fn check(
    ok: bool,
    field: &'static str,
    code: &'static str,
    problem: &'static str,
) -> Result<(), SeatError> {
    if ok {
        Ok(())
    } else {
        Err(SeatError::new(field, code, problem))
    }
}

pub(crate) fn finite_vec(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

pub(crate) fn finite_quat(q: Quaternion) -> bool {
    finite_vec(q.v) && q.s.is_finite()
}

pub(crate) fn finite_transform(t: Transform) -> bool {
    finite_vec(t.p) && finite_quat(t.q)
}

/// Reference up axis used when offsetting or launching an exiting occupant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UpAxis {
    /// The carrier's local `+Y` axis rotated into world space, falling back to world `+Y`.
    #[default]
    CarrierUp,
    /// World `+Y` (`(0, 1, 0)`).
    WorldUp,
    /// The seat's world `+Y` axis (including any articulated mount rotation), falling back to world `+Y`.
    SeatUp,
}

impl StateHash for UpAxis {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::CarrierUp => 0u64,
            Self::WorldUp => 1u64,
            Self::SeatUp => 2u64,
        };
        mix.u64(tag);
    }
}

/// Orientation assigned to an occupant when leaving or ejecting from a seat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExitOrientation {
    /// Match the carrier's world rotation.
    #[default]
    MatchCarrier,
    /// Level upright quaternion (`+Y` up) with yaw aligned to the carrier's horizontal forward axis.
    UprightFromCarrierForward,
    /// Match the seat's world rotation (including any articulated mount angles).
    MatchSeat,
}

impl StateHash for ExitOrientation {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::MatchCarrier => 0u64,
            Self::UprightFromCarrierForward => 1u64,
            Self::MatchSeat => 2u64,
        };
        mix.u64(tag);
    }
}

/// How much of the carrier's velocity an exiting or ejected occupant inherits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VelocityInheritance {
    /// Inherit zero carrier velocity.
    None,
    /// Inherit the carrier's linear velocity `v_carrier`.
    #[default]
    CarrierLinear,
    /// Inherit rigid-body point velocity `v_carrier + omega_carrier x (exit_pos - carrier_pos)`.
    RigidPoint,
    /// Inherit a fixed scalar share of the carrier's linear velocity (`v_carrier * factor`).
    ScaledLinear {
        /// Finite scale factor (`>= 0`).
        factor: f32,
    },
}

impl StateHash for VelocityInheritance {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::None => mix.u64(0),
            Self::CarrierLinear => mix.u64(1),
            Self::RigidPoint => mix.u64(2),
            Self::ScaledLinear { factor } => {
                mix.u64(3);
                factor.hash_into(mix);
            }
        }
    }
}

/// Point on the carrier from which boarding reach is measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RangeOrigin {
    /// Measure distance from the carrier origin.
    #[default]
    Carrier,
    /// Measure distance from the candidate seat's world anchor.
    Seat,
}

impl StateHash for RangeOrigin {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::Carrier => 0u64,
            Self::Seat => 1u64,
        };
        mix.u64(tag);
    }
}

/// Distance gate for boarding a carrier or seat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RangeRule {
    /// Boarding succeeds from any position.
    Unlimited,
    /// Boarding requires `|occupant_pos - origin|^2 <= reach^2` where
    /// `reach = distance + (if add_carrier_radius { carrier_radius } else { 0.0 })`.
    Within {
        /// Base reach distance in meters (`>= 0`).
        distance: f32,
        /// Add [`CarrierSeatConfig::carrier_radius`] to `distance`.
        add_carrier_radius: bool,
        /// Which point distance is measured against.
        origin: RangeOrigin,
    },
}

impl Default for RangeRule {
    fn default() -> Self {
        Self::Within {
            distance: DEFAULT_ENTER_RANGE,
            add_carrier_radius: true,
            origin: RangeOrigin::Carrier,
        }
    }
}

impl StateHash for RangeRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Unlimited => mix.u64(0),
            Self::Within {
                distance,
                add_carrier_radius,
                origin,
            } => {
                mix.u64(1);
                distance.hash_into(mix);
                add_carrier_radius.hash_into(mix);
                origin.hash_into(mix);
            }
        }
    }
}

/// Gate connecting seat operations to a carrier's timed [`crate::modes::ModeMachine`] (ADR-14258).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ModeGate {
    /// Always open regardless of mode machine state.
    #[default]
    Always,
    /// Open only when the carrier's mode machine is settled in one of the listed states.
    SettledIn(Vec<StateId>),
    /// Open when settled in one of `states`, or while moving forward into one of `states` with
    /// `elapsed >= min_elapsed`.
    InStatesAllowMoving {
        /// Permitted target/settled states.
        states: Vec<StateId>,
        /// Minimum elapsed ticks while moving forward into an allowed state.
        min_elapsed: u32,
    },
    /// Open whenever the mode machine is settled in any state (closed during transitions).
    NotMoving,
    /// Ask [`super::SeatHooks::allow_gate`] with this hook id.
    Hook(crate::modes::HookId),
}

impl StateHash for ModeGate {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Always => mix.u64(0),
            Self::SettledIn(states) => {
                mix.u64(1);
                mix.u64(states.len() as u64);
                for s in states {
                    mix.u64(u64::from(s.0));
                }
            }
            Self::InStatesAllowMoving { states, min_elapsed } => {
                mix.u64(2);
                mix.u64(states.len() as u64);
                for s in states {
                    mix.u64(u64::from(s.0));
                }
                mix.u64(u64::from(*min_elapsed));
            }
            Self::NotMoving => mix.u64(3),
            Self::Hook(h) => {
                mix.u64(4);
                mix.u64(u64::from(h.0));
            }
        }
    }
}

/// When an [`AutoUnloadRule`] triggers on a carrier's mode machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AutoUnloadTrigger {
    /// Fire on the tick a [`crate::modes::ModeEvent::EnterState`] for `state` arrives.
    #[default]
    OnEnterEvent,
    /// Fire on any tick the mode machine is settled in `state` while eligible seats are occupied.
    WhileSettled,
}

impl StateHash for AutoUnloadTrigger {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::OnEnterEvent => 0u64,
            Self::WhileSettled => 1u64,
        };
        mix.u64(tag);
    }
}

/// Which occupied seats an unload operation disembarks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AutoUnloadRoles {
    /// Unload every occupied seat.
    All,
    /// Unload only [`SeatRole::Passenger`] seats, leaving crew (pilot, gunner, commander) aboard.
    #[default]
    PassengersOnly,
    /// Unload every occupied seat whose [`SeatRole::mask_bit`] overlaps `mask`.
    RoleMask(u32),
}

impl AutoUnloadRoles {
    /// Whether `role` matches this unload selector.
    #[must_use]
    pub const fn matches(self, role: SeatRole) -> bool {
        match self {
            Self::All => true,
            Self::PassengersOnly => matches!(role, SeatRole::Passenger),
            Self::RoleMask(mask) => (role.mask_bit() & mask) != 0,
        }
    }
}

impl StateHash for AutoUnloadRoles {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::All => mix.u64(0),
            Self::PassengersOnly => mix.u64(1),
            Self::RoleMask(mask) => {
                mix.u64(2);
                mix.u64(u64::from(mask));
            }
        }
    }
}

/// Automatic disembark rule tied to a carrier's [`crate::modes::ModeMachine`] (for example an APC
/// finishing its deploy transition).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoUnloadRule {
    /// Mode state that triggers unloading.
    pub state: StateId,
    /// Which seats unload.
    pub roles: AutoUnloadRoles,
    /// Edge-triggered (`OnEnterEvent`) or level-triggered (`WhileSettled`).
    pub trigger: AutoUnloadTrigger,
}

impl StateHash for AutoUnloadRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.state.0));
        self.roles.hash_into(mix);
        self.trigger.hash_into(mix);
    }
}

/// Team membership requirement for boarding a carrier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TeamRule {
    /// Any team may board.
    Any,
    /// If the carrier is empty (or has team `0`), any team may board and sets the carrier's team;
    /// while occupied, only occupants matching the carrier's team may board.
    #[default]
    SameOrNeutral,
    /// Only occupants whose team equals the carrier's current team may board.
    SameAsCarrierOnly,
}

impl StateHash for TeamRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::Any => 0u64,
            Self::SameOrNeutral => 1u64,
            Self::SameAsCarrierOnly => 2u64,
        };
        mix.u64(tag);
    }
}

/// What happens when a board request targets a seat that is already occupied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OccupiedPolicy {
    /// Refuse with [`super::SeatRefusal::SeatOccupied`] (or [`super::SeatRefusal::CarrierFull`]).
    #[default]
    Refuse,
    /// Eject the current occupant non-destructively (reason `Displaced`) and seat the newcomer,
    /// provided the board request sets `allow_displace: true`.
    DisplaceEject,
    /// Disembark the current occupant cleanly (reason `Displaced`) and seat the newcomer, provided
    /// the board request sets `allow_displace: true`.
    DisplaceLeave,
}

impl StateHash for OccupiedPolicy {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::Refuse => 0u64,
            Self::DisplaceEject => 1u64,
            Self::DisplaceLeave => 2u64,
        };
        mix.u64(tag);
    }
}

/// Which manual ejects trigger [`DeliberateEjectEffect::DestroyCarrier`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeliberateEjectScope {
    /// Any deliberate eject from any seat destroys the carrier.
    AnySeat,
    /// Only a deliberate eject from a [`SeatRole::Pilot`] seat destroys the carrier.
    #[default]
    PilotSeat,
    /// Destroys the carrier only when the deliberate eject leaves zero occupants aboard.
    LastOccupant,
}

impl StateHash for DeliberateEjectScope {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::AnySeat => 0u64,
            Self::PilotSeat => 1u64,
            Self::LastOccupant => 2u64,
        };
        mix.u64(tag);
    }
}

/// Effect of a deliberate manual eject on the carrier itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeliberateEjectEffect {
    /// Carrier stays intact and empty (marked abandoned when zero occupants remain).
    #[default]
    KeepCarrier,
    /// Deliberate eject scuttles the carrier (emits `CarrierScuttled` and triggers destruction for
    /// any remaining occupants per [`CarrierDestroyedPolicy`]). Non-deliberate ejects such as
    /// displacement leave the carrier intact.
    DestroyCarrier {
        /// Which seat ejects trigger scuttling.
        scope: DeliberateEjectScope,
    },
}

impl StateHash for DeliberateEjectEffect {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::KeepCarrier => mix.u64(0),
            Self::DestroyCarrier { scope } => {
                mix.u64(1);
                scope.hash_into(mix);
            }
        }
    }
}

/// Fate of one seated occupant when their carrier is destroyed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DestroyedSeatAction {
    /// Launch the occupant with the seat's eject profile and enter airborne flight.
    #[default]
    Eject,
    /// Disembark the occupant with the seat's leave profile.
    Leave,
    /// Kill the occupant inside the carrier (`OccupantKilled`).
    Kill,
}

impl StateHash for DestroyedSeatAction {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::Eject => 0u64,
            Self::Leave => 1u64,
            Self::Kill => 2u64,
        };
        mix.u64(tag);
    }
}

/// Policy applied to every occupied (or boarding/leaving) seat when a carrier is destroyed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CarrierDestroyedPolicy {
    /// Eject every occupied seat in ascending seat index order.
    #[default]
    EjectAll,
    /// Kill every occupied seat in ascending seat index order.
    KillAll,
    /// Select the action by [`SeatRole`].
    ByRole {
        /// Action for [`SeatRole::Pilot`] seats.
        pilot: DestroyedSeatAction,
        /// Action for [`SeatRole::Gunner`] seats.
        gunner: DestroyedSeatAction,
        /// Action for [`SeatRole::Passenger`] seats.
        passenger: DestroyedSeatAction,
        /// Action for [`SeatRole::Commander`] seats.
        commander: DestroyedSeatAction,
        /// Action for [`SeatRole::Custom`] seats.
        custom: DestroyedSeatAction,
    },
    /// Ask [`super::SeatHooks::on_carrier_destroyed`] for each occupied seat.
    Hook(crate::modes::HookId),
}

impl StateHash for CarrierDestroyedPolicy {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::EjectAll => mix.u64(0),
            Self::KillAll => mix.u64(1),
            Self::ByRole {
                pilot,
                gunner,
                passenger,
                commander,
                custom,
            } => {
                mix.u64(2);
                pilot.hash_into(mix);
                gunner.hash_into(mix);
                passenger.hash_into(mix);
                commander.hash_into(mix);
                custom.hash_into(mix);
            }
            Self::Hook(h) => {
                mix.u64(3);
                mix.u64(u64::from(h.0));
            }
        }
    }
}

/// Altitude check for controlled leaving (`SeatCommand::Leave`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LeaveAltitudeRule {
    /// Controlled leaving is permitted at any height above the floor.
    #[default]
    AlwaysLeave,
    /// When height above the sampled floor exceeds `max_height` (or no floor exists), convert the
    /// leave command into an eject with reason `HighAltitudeLeave`.
    ConvertToEjectAbove {
        /// Maximum height above floor in meters for a controlled exit (`>= 0`).
        max_height: f32,
    },
    /// Refuse leaving with `ExitAltitudeRefused` when height above floor exceeds `max_height`.
    RefuseAbove {
        /// Maximum height above floor in meters (`>= 0`).
        max_height: f32,
    },
}

impl StateHash for LeaveAltitudeRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::AlwaysLeave => mix.u64(0),
            Self::ConvertToEjectAbove { max_height } => {
                mix.u64(1);
                max_height.hash_into(mix);
            }
            Self::RefuseAbove { max_height } => {
                mix.u64(2);
                max_height.hash_into(mix);
            }
        }
    }
}

/// Placement rule for controlled disembarking (`Leave` and `UnloadAll`).
#[derive(Clone, Debug, PartialEq)]
pub enum ExitPlacement {
    /// Place at `compose(carrier, seat.local_frame)` shifted by `local_offset` in the seat frame.
    SeatOffset {
        /// Offset in the seat's local frame, meters.
        local_offset: Vec3,
    },
    /// Place at `carrier.p + carrier.q.rotate(local_offset)`.
    CarrierOffset {
        /// Offset in the carrier's local frame, meters.
        local_offset: Vec3,
    },
    /// Centered lateral row behind the carrier along `-forward_local` at distance
    /// `carrier_radius + behind_offset`, with `spacing` meters between adjacent exits.
    ///
    /// For exit `i` of `n` exiting together:
    /// `across = (i as f32 - ((n.saturating_sub(1)) as f32) * 0.5) * spacing`.
    FormationRow {
        /// Additional distance behind `carrier_radius`, meters (`>= 0`).
        behind_offset: f32,
        /// Lateral spacing between adjacent occupants, meters (`>= 0`).
        spacing: f32,
        /// Local vertical offset along `+Y`, meters.
        up_offset: f32,
    },
    /// Probe candidate local offsets in order via [`super::SeatWorld::is_exit_clear`]; the first
    /// clear candidate wins, otherwise the exit is refused with `ExitBlocked`.
    CandidateOffsets {
        /// Ordered local-space candidate positions (1..=[`MAX_CANDIDATE_EXITS`]).
        offsets: Vec<Vec3>,
        /// Occupant clearance radius passed to `is_exit_clear`, meters (`>= 0`).
        occupant_radius: f32,
    },
}

impl Default for ExitPlacement {
    fn default() -> Self {
        Self::FormationRow {
            behind_offset: 1.5,
            spacing: 1.8,
            up_offset: 0.0,
        }
    }
}

impl StateHash for ExitPlacement {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::SeatOffset { local_offset } => {
                mix.u64(0);
                local_offset.hash_into(mix);
            }
            Self::CarrierOffset { local_offset } => {
                mix.u64(1);
                local_offset.hash_into(mix);
            }
            Self::FormationRow {
                behind_offset,
                spacing,
                up_offset,
            } => {
                mix.u64(2);
                behind_offset.hash_into(mix);
                spacing.hash_into(mix);
                up_offset.hash_into(mix);
            }
            Self::CandidateOffsets {
                offsets,
                occupant_radius,
            } => {
                mix.u64(3);
                mix.u64(offsets.len() as u64);
                for o in offsets {
                    o.hash_into(mix);
                }
                occupant_radius.hash_into(mix);
            }
        }
    }
}

/// Parameters governing controlled exit (`Leave` and `UnloadAll`).
#[derive(Clone, Debug, PartialEq)]
pub struct LeaveProfile {
    /// How the exit world position is chosen.
    pub placement: ExitPlacement,
    /// Orientation assigned to the exiting occupant.
    pub orientation: ExitOrientation,
    /// Carrier velocity share inherited on exit.
    pub inherit_velocity: VelocityInheritance,
    /// Upward pop velocity along world `+Y`, m/s (`>= 0`).
    pub pop_up_speed: f32,
    /// Additional velocity along the carrier's forward axis, m/s.
    pub forward_speed: f32,
    /// Additional velocity along the carrier's right axis, m/s.
    pub lateral_speed: f32,
    /// Optional altitude check before permitting controlled exit.
    pub altitude_rule: LeaveAltitudeRule,
    /// Snap the exit position's Y coordinate to the sampled floor height when a floor exists.
    pub snap_to_floor: bool,
    /// Run [`super::SeatWorld::constrain_roof`] between carrier origin and exit position.
    pub constrain_roof: bool,
    /// Carrier-local forward axis (unit direction; default `-Z`).
    pub forward_local: Vec3,
    /// Carrier-local right axis (unit direction; default `+X`).
    pub right_local: Vec3,
}

impl Default for LeaveProfile {
    fn default() -> Self {
        Self {
            placement: ExitPlacement::default(),
            orientation: ExitOrientation::UprightFromCarrierForward,
            inherit_velocity: VelocityInheritance::CarrierLinear,
            pop_up_speed: 0.0,
            forward_speed: 0.0,
            lateral_speed: 0.0,
            altitude_rule: LeaveAltitudeRule::AlwaysLeave,
            snap_to_floor: true,
            constrain_roof: true,
            forward_local: DEFAULT_FORWARD_LOCAL,
            right_local: DEFAULT_RIGHT_LOCAL,
        }
    }
}

impl StateHash for LeaveProfile {
    fn hash_into(&self, mix: &mut Mix) {
        self.placement.hash_into(mix);
        self.orientation.hash_into(mix);
        self.inherit_velocity.hash_into(mix);
        self.pop_up_speed.hash_into(mix);
        self.forward_speed.hash_into(mix);
        self.lateral_speed.hash_into(mix);
        self.altitude_rule.hash_into(mix);
        self.snap_to_floor.hash_into(mix);
        self.constrain_roof.hash_into(mix);
        self.forward_local.hash_into(mix);
        self.right_local.hash_into(mix);
    }
}

/// Origin rule for pilot/occupant ejection launch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EjectOrigin {
    /// Start at the seat world anchor (`compose(carrier, seat.local_frame).p`) plus `up_offset`
    /// along `up_axis`.
    SeatAnchor {
        /// Offset along `up_axis`, meters.
        up_offset: f32,
        /// Which up axis `up_offset` applies along.
        up_axis: UpAxis,
    },
    /// Start at `carrier.p` plus `up_offset` along `up_axis`.
    CarrierOrigin {
        /// Offset along `up_axis`, meters.
        up_offset: f32,
        /// Which up axis `up_offset` applies along.
        up_axis: UpAxis,
    },
    /// Start at `carrier.p + carrier.q.rotate(offset)`.
    LocalOffset(Vec3),
}

impl Default for EjectOrigin {
    fn default() -> Self {
        Self::SeatAnchor {
            up_offset: 1.2,
            up_axis: UpAxis::CarrierUp,
        }
    }
}

impl StateHash for EjectOrigin {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::SeatAnchor { up_offset, up_axis } => {
                mix.u64(0);
                up_offset.hash_into(mix);
                up_axis.hash_into(mix);
            }
            Self::CarrierOrigin { up_offset, up_axis } => {
                mix.u64(1);
                up_offset.hash_into(mix);
                up_axis.hash_into(mix);
            }
            Self::LocalOffset(v) => {
                mix.u64(2);
                v.hash_into(mix);
            }
        }
    }
}

/// Parameters governing an emergency/pilot ejection launch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EjectProfile {
    /// Launch origin formula.
    pub origin: EjectOrigin,
    /// Primary upward launch direction axis.
    pub launch_axis: UpAxis,
    /// Launch speed along `launch_axis`, m/s (`>= 0`).
    pub up_speed: f32,
    /// Additional launch speed along carrier forward, m/s.
    pub forward_speed: f32,
    /// Additional launch speed along carrier right, m/s.
    pub lateral_speed: f32,
    /// Carrier velocity inherited at launch.
    pub inherit_velocity: VelocityInheritance,
    /// Initial orientation of the ejected body.
    pub orientation: ExitOrientation,
    /// Constrain the launch position and velocity against overhead roofs.
    pub constrain_roof: bool,
    /// Carrier-local forward axis (default `-Z`).
    pub forward_local: Vec3,
    /// Carrier-local right axis (default `+X`).
    pub right_local: Vec3,
}

impl Default for EjectProfile {
    fn default() -> Self {
        Self {
            origin: EjectOrigin::default(),
            launch_axis: UpAxis::CarrierUp,
            up_speed: 24.0,
            forward_speed: 0.0,
            lateral_speed: 0.0,
            inherit_velocity: VelocityInheritance::CarrierLinear,
            orientation: ExitOrientation::UprightFromCarrierForward,
            constrain_roof: true,
            forward_local: DEFAULT_FORWARD_LOCAL,
            right_local: DEFAULT_RIGHT_LOCAL,
        }
    }
}

impl StateHash for EjectProfile {
    fn hash_into(&self, mix: &mut Mix) {
        self.origin.hash_into(mix);
        self.launch_axis.hash_into(mix);
        self.up_speed.hash_into(mix);
        self.forward_speed.hash_into(mix);
        self.lateral_speed.hash_into(mix);
        self.inherit_velocity.hash_into(mix);
        self.orientation.hash_into(mix);
        self.constrain_roof.hash_into(mix);
        self.forward_local.hash_into(mix);
        self.right_local.hash_into(mix);
    }
}

/// Definition of a single seat mounted on a carrier.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatDef {
    /// Functional role of this seat.
    pub role: SeatRole,
    /// Seat anchor frame in carrier body space (composed with carrier pose via `mount::compose`).
    pub local_frame: Transform,
    /// Optional articulated yaw/pitch mount (ADR-14257) anchored at `local_frame`.
    pub mount: Option<MountSettings>,
    /// Optional per-seat boarding range override; `None` inherits the carrier default.
    pub range_override: Option<RangeRule>,
    /// Whole ticks required to board this seat (`0` = instant).
    pub board_ticks: u32,
    /// Whole ticks required to leave this seat (`0` = instant).
    pub leave_ticks: u32,
    /// Default occupant mass in kilograms when a board command supplies `0` or omits mass.
    pub default_occupant_mass: f32,
    /// Optional per-seat leave profile override; `None` inherits `CarrierSeatConfig::default_leave`.
    pub leave_profile: Option<LeaveProfile>,
    /// Optional per-seat eject profile override; `None` inherits `CarrierSeatConfig::default_eject`.
    pub eject_profile: Option<EjectProfile>,
    /// Whether this seat starts enabled.
    pub enabled: bool,
    /// Optional bitmask of permitted occupant role bits (`None` = any occupant allowed).
    pub allowed_roles: Option<u32>,
    /// Whether an occupant seated here may switch to another seat on the same carrier.
    pub can_switch_from: bool,
    /// Whether an occupant from another seat on the same carrier may switch into this seat.
    pub can_switch_to: bool,
}

impl Default for SeatDef {
    fn default() -> Self {
        Self {
            role: SeatRole::Pilot,
            local_frame: Transform::IDENTITY,
            mount: None,
            range_override: None,
            board_ticks: 0,
            leave_ticks: 0,
            default_occupant_mass: DEFAULT_OCCUPANT_MASS,
            leave_profile: None,
            eject_profile: None,
            enabled: true,
            allowed_roles: None,
            can_switch_from: true,
            can_switch_to: true,
        }
    }
}

impl SeatDef {
    /// Create a fixed seat of `role` at `local_position` with identity orientation.
    #[must_use]
    pub fn fixed(role: SeatRole, local_position: Vec3) -> Self {
        Self {
            role,
            local_frame: Transform::new(local_position, Quaternion::IDENTITY),
            ..Self::default()
        }
    }

    /// Create an articulated seat (for example a gunner turret) with `mount` at `local_frame`.
    #[must_use]
    pub fn mounted(role: SeatRole, local_frame: Transform, mount: MountSettings) -> Self {
        Self {
            role,
            local_frame,
            mount: Some(mount),
            ..Self::default()
        }
    }
}

impl StateHash for SeatDef {
    fn hash_into(&self, mix: &mut Mix) {
        self.role.hash_into(mix);
        self.local_frame.p.hash_into(mix);
        self.local_frame.q.hash_into(mix);
        match &self.mount {
            None => mix.u64(0),
            Some(m) => {
                mix.u64(1);
                hash_mount_settings(m, mix);
            }
        }
        match self.range_override {
            None => mix.u64(0),
            Some(r) => {
                mix.u64(1);
                r.hash_into(mix);
            }
        }
        mix.u64(u64::from(self.board_ticks));
        mix.u64(u64::from(self.leave_ticks));
        self.default_occupant_mass.hash_into(mix);
        match &self.leave_profile {
            None => mix.u64(0),
            Some(p) => {
                mix.u64(1);
                p.hash_into(mix);
            }
        }
        match self.eject_profile {
            None => mix.u64(0),
            Some(p) => {
                mix.u64(1);
                p.hash_into(mix);
            }
        }
        self.enabled.hash_into(mix);
        match self.allowed_roles {
            None => mix.u64(0),
            Some(mask) => {
                mix.u64(1);
                mix.u64(u64::from(mask));
            }
        }
        self.can_switch_from.hash_into(mix);
        self.can_switch_to.hash_into(mix);
    }
}

fn hash_mount_settings(m: &MountSettings, mix: &mut Mix) {
    use crate::mount::{
        AngleLimit, AngleWrap, AxisSettings, JointOrder, LeadRule, Stabilization, TargetRule, Tracking,
    };
    let hash_axis = |a: &AxisSettings, mix: &mut Mix| {
        match a.limit {
            AngleLimit::Unlimited => mix.u64(0),
            AngleLimit::Symmetric { half_range } => {
                mix.u64(1);
                half_range.hash_into(mix);
            }
            AngleLimit::Asymmetric { min, max } => {
                mix.u64(2);
                min.hash_into(mix);
                max.hash_into(mix);
            }
            AngleLimit::Hook => mix.u64(3),
        }
        match a.max_rate {
            None => mix.u64(0),
            Some(v) => {
                mix.u64(1);
                v.hash_into(mix);
            }
        }
        match a.max_accel {
            None => mix.u64(0),
            Some(v) => {
                mix.u64(1);
                v.hash_into(mix);
            }
        }
        mix.u64(match a.wrap {
            AngleWrap::Wrap => 0,
            AngleWrap::Accumulate => 1,
        });
        mix.u64(match a.target_rule {
            TargetRule::Nearest => 0,
            TargetRule::Direct => 1,
        });
        a.inertia.hash_into(mix);
    };
    mix.u64(match m.order {
        JointOrder::YawThenPitch => 0,
        JointOrder::PitchThenYaw => 1,
    });
    hash_axis(&m.yaw, mix);
    hash_axis(&m.pitch, mix);
    match m.tracking {
        Tracking::Snap => mix.u64(0),
        Tracking::RateLimited => mix.u64(1),
        Tracking::Pd { kp, kd } => {
            mix.u64(2);
            kp.hash_into(mix);
            kd.hash_into(mix);
        }
        Tracking::Hook => mix.u64(3),
    }
    mix.u64(match m.stabilization {
        Stabilization::Parent => 0,
        Stabilization::World => 1,
    });
    mix.u64(match m.parent_sample {
        ParentSample::BeforeStep => 0,
        ParentSample::AfterStep => 1,
    });
    match m.lead {
        LeadRule::Direct => mix.u64(0),
        LeadRule::Linear {
            projectile_speed,
            iterations,
        } => {
            mix.u64(1);
            projectile_speed.hash_into(mix);
            mix.u64(u64::from(iterations));
        }
        LeadRule::Hook => mix.u64(2),
    }
    m.base.p.hash_into(mix);
    m.base.q.hash_into(mix);
    m.inner_offset.hash_into(mix);
    m.muzzle_offset.hash_into(mix);
    m.gimbal_epsilon.hash_into(mix);
    m.aim_degenerate_sq.hash_into(mix);
}

/// Complete seat configuration for one carrier class.
#[derive(Clone, Debug, PartialEq)]
pub struct CarrierSeatConfig {
    /// Ordered seats on this carrier (`1..=MAX_SEATS_PER_CARRIER`).
    pub seats: Vec<SeatDef>,
    /// Carrier footprint radius in meters (`>= 0`), used by range checks and formation exits.
    pub carrier_radius: f32,
    /// Default boarding range rule for seats without a per-seat override.
    pub default_range: RangeRule,
    /// Mode-machine gate for boarding (ADR-14258).
    pub board_gate: ModeGate,
    /// Mode-machine gate for controlled leaving and unloading (ADR-14258).
    pub leave_gate: ModeGate,
    /// Mode-machine gate for manual ejects (default `ModeGate::Always`).
    pub eject_gate: ModeGate,
    /// Optional automatic unload triggered by the carrier's mode machine.
    pub auto_unload: Option<AutoUnloadRule>,
    /// Team check applied when boarding.
    pub team_rule: TeamRule,
    /// Behavior when boarding targets an occupied seat.
    pub occupied_policy: OccupiedPolicy,
    /// Default controlled exit profile.
    pub default_leave: LeaveProfile,
    /// Default emergency ejection profile.
    pub default_eject: EjectProfile,
    /// Effect of a deliberate manual eject on the carrier.
    pub deliberate_eject_effect: DeliberateEjectEffect,
    /// Policy for seated occupants when the carrier is destroyed.
    pub destroyed_policy: CarrierDestroyedPolicy,
    /// Flight and landing rules applied to ejected occupants.
    pub eject_flight: EjectFlightParams,
    /// Which carrier pose sample (`BeforeStep` or `AfterStep`, ADR-14257) seat transforms and
    /// launches read.
    pub pose_sample: ParentSample,
}

impl Default for CarrierSeatConfig {
    fn default() -> Self {
        Self {
            seats: vec![SeatDef::fixed(SeatRole::Pilot, Vec3::new(0.0, 1.0, 0.0))],
            carrier_radius: 2.5,
            default_range: RangeRule::default(),
            board_gate: ModeGate::Always,
            leave_gate: ModeGate::Always,
            eject_gate: ModeGate::Always,
            auto_unload: None,
            team_rule: TeamRule::SameOrNeutral,
            occupied_policy: OccupiedPolicy::Refuse,
            default_leave: LeaveProfile::default(),
            default_eject: EjectProfile::default(),
            deliberate_eject_effect: DeliberateEjectEffect::KeepCarrier,
            destroyed_policy: CarrierDestroyedPolicy::EjectAll,
            eject_flight: EjectFlightParams::default(),
            pose_sample: ParentSample::AfterStep,
        }
    }
}

impl CarrierSeatConfig {
    /// Build a standard troop-carrier preset: 1 pilot seat plus `passenger_count` passenger seats
    /// (clamped by [`Self::validate`]), with `auto_unload` optional via fields.
    #[must_use]
    pub fn troop_carrier(passenger_count: u16) -> Self {
        let mut seats = Vec::with_capacity(1 + usize::from(passenger_count));
        seats.push(SeatDef::fixed(SeatRole::Pilot, Vec3::new(0.0, 1.2, -1.5)));
        for i in 0..passenger_count {
            let side = if i.is_multiple_of(2) { -0.7 } else { 0.7 };
            let row = f32::from(i / 2);
            seats.push(SeatDef::fixed(
                SeatRole::Passenger,
                Vec3::new(side, 0.9, 0.4 + row * 0.8),
            ));
        }
        Self {
            seats,
            ..Self::default()
        }
    }

    /// Validate every constant, rule and nested [`MountSettings`].
    pub fn validate(&self) -> Result<(), SeatError> {
        check(
            !self.seats.is_empty(),
            "seats",
            "no_seats",
            "carrier must define at least one seat",
        )?;
        check(
            self.seats.len() <= MAX_SEATS_PER_CARRIER,
            "seats",
            "too_many_seats",
            "seat count exceeds MAX_SEATS_PER_CARRIER (256)",
        )?;
        check(
            self.carrier_radius.is_finite() && self.carrier_radius >= 0.0,
            "carrier_radius",
            "bad_carrier_radius",
            "must be finite and >= 0",
        )?;
        validate_range_rule(self.default_range, "default_range")?;
        validate_mode_gate(&self.board_gate, "board_gate")?;
        validate_mode_gate(&self.leave_gate, "leave_gate")?;
        validate_mode_gate(&self.eject_gate, "eject_gate")?;
        validate_leave_profile(&self.default_leave, "default_leave")?;
        validate_eject_profile(&self.default_eject, "default_eject")?;
        self.eject_flight.validate()?;

        for seat in &self.seats {
            check(
                finite_transform(seat.local_frame),
                "seats.local_frame",
                "bad_seat_frame",
                "seat local_frame must be finite",
            )?;
            check(
                seat.default_occupant_mass.is_finite() && seat.default_occupant_mass >= 0.0,
                "seats.default_occupant_mass",
                "bad_mass",
                "must be finite and >= 0",
            )?;
            if let Some(m) = &seat.mount {
                m.validate().map_err(|_| {
                    SeatError::new(
                        "seats.mount",
                        "bad_seat_mount",
                        "seat MountSettings failed validation",
                    )
                })?;
            }
            if let Some(r) = seat.range_override {
                validate_range_rule(r, "seats.range_override")?;
            }
            if let Some(lp) = &seat.leave_profile {
                validate_leave_profile(lp, "seats.leave_profile")?;
            }
            if let Some(ep) = &seat.eject_profile {
                validate_eject_profile(ep, "seats.eject_profile")?;
            }
        }
        Ok(())
    }

    /// Deterministic 64-bit fingerprint of the carrier seat configuration, folded into
    /// [`super::SeatCarrierState`]'s [`StateHash`] and verified on state restore.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut mix = Mix::new(u64::from_le_bytes(*b"RGSEATCF"));
        self.hash_into(&mut mix);
        mix.finish()
    }
}

impl StateHash for CarrierSeatConfig {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.seats.len() as u64);
        for seat in &self.seats {
            seat.hash_into(mix);
        }
        self.carrier_radius.hash_into(mix);
        self.default_range.hash_into(mix);
        self.board_gate.hash_into(mix);
        self.leave_gate.hash_into(mix);
        self.eject_gate.hash_into(mix);
        match self.auto_unload {
            None => mix.u64(0),
            Some(r) => {
                mix.u64(1);
                r.hash_into(mix);
            }
        }
        self.team_rule.hash_into(mix);
        self.occupied_policy.hash_into(mix);
        self.default_leave.hash_into(mix);
        self.default_eject.hash_into(mix);
        self.deliberate_eject_effect.hash_into(mix);
        self.destroyed_policy.hash_into(mix);
        self.eject_flight.hash_into(mix);
        mix.u64(match self.pose_sample {
            ParentSample::BeforeStep => 0,
            ParentSample::AfterStep => 1,
        });
    }
}

fn validate_range_rule(rule: RangeRule, field: &'static str) -> Result<(), SeatError> {
    if let RangeRule::Within { distance, .. } = rule {
        check(
            distance.is_finite() && distance >= 0.0,
            field,
            "bad_range",
            "distance must be finite and >= 0",
        )?;
    }
    Ok(())
}

fn validate_mode_gate(gate: &ModeGate, field: &'static str) -> Result<(), SeatError> {
    match gate {
        ModeGate::Always | ModeGate::NotMoving | ModeGate::Hook(_) => Ok(()),
        ModeGate::SettledIn(states)
        | ModeGate::InStatesAllowMoving {
            states,
            min_elapsed: _,
        } => {
            check(
                !states.is_empty(),
                field,
                "empty_gate_states",
                "mode gate state list must not be empty",
            )?;
            check(
                states.len() <= MAX_GATE_STATES,
                field,
                "too_many_gate_states",
                "mode gate state list exceeds MAX_GATE_STATES (32)",
            )
        }
    }
}

fn validate_velocity_inheritance(rule: VelocityInheritance, field: &'static str) -> Result<(), SeatError> {
    if let VelocityInheritance::ScaledLinear { factor } = rule {
        check(
            factor.is_finite() && factor >= 0.0,
            field,
            "bad_velocity_scale",
            "factor must be finite and >= 0",
        )?;
    }
    Ok(())
}

fn validate_axis_vec(v: Vec3, field: &'static str) -> Result<(), SeatError> {
    check(
        finite_vec(v) && v.length_squared() > TINY_SQ,
        field,
        "bad_axis",
        "local axis must be finite and nonzero",
    )
}

fn validate_leave_profile(p: &LeaveProfile, field: &'static str) -> Result<(), SeatError> {
    match &p.placement {
        ExitPlacement::SeatOffset { local_offset } | ExitPlacement::CarrierOffset { local_offset } => {
            check(
                finite_vec(*local_offset),
                field,
                "bad_exit_offset",
                "local_offset must be finite",
            )?;
        }
        ExitPlacement::FormationRow {
            behind_offset,
            spacing,
            up_offset,
        } => {
            check(
                behind_offset.is_finite() && *behind_offset >= 0.0,
                field,
                "bad_formation",
                "behind_offset must be finite and >= 0",
            )?;
            check(
                spacing.is_finite() && *spacing >= 0.0,
                field,
                "bad_formation",
                "spacing must be finite and >= 0",
            )?;
            check(
                up_offset.is_finite(),
                field,
                "bad_formation",
                "up_offset must be finite",
            )?;
        }
        ExitPlacement::CandidateOffsets {
            offsets,
            occupant_radius,
        } => {
            check(
                !offsets.is_empty() && offsets.len() <= MAX_CANDIDATE_EXITS,
                field,
                "bad_candidates",
                "candidate offsets must have 1..=16 entries",
            )?;
            check(
                occupant_radius.is_finite() && *occupant_radius >= 0.0,
                field,
                "bad_candidates",
                "occupant_radius must be finite and >= 0",
            )?;
            for &o in offsets {
                check(
                    finite_vec(o),
                    field,
                    "bad_candidates",
                    "each candidate offset must be finite",
                )?;
            }
        }
    }
    validate_velocity_inheritance(p.inherit_velocity, field)?;
    check(
        p.pop_up_speed.is_finite() && p.pop_up_speed >= 0.0,
        field,
        "bad_exit_speed",
        "pop_up_speed must be finite and >= 0",
    )?;
    check(
        p.forward_speed.is_finite(),
        field,
        "bad_exit_speed",
        "forward_speed must be finite",
    )?;
    check(
        p.lateral_speed.is_finite(),
        field,
        "bad_exit_speed",
        "lateral_speed must be finite",
    )?;
    match p.altitude_rule {
        LeaveAltitudeRule::AlwaysLeave => {}
        LeaveAltitudeRule::ConvertToEjectAbove { max_height }
        | LeaveAltitudeRule::RefuseAbove { max_height } => {
            check(
                max_height.is_finite() && max_height >= 0.0,
                field,
                "bad_altitude_rule",
                "max_height must be finite and >= 0",
            )?;
        }
    }
    validate_axis_vec(p.forward_local, field)?;
    validate_axis_vec(p.right_local, field)?;
    Ok(())
}

fn validate_eject_profile(p: &EjectProfile, field: &'static str) -> Result<(), SeatError> {
    match p.origin {
        EjectOrigin::SeatAnchor { up_offset, .. } | EjectOrigin::CarrierOrigin { up_offset, .. } => {
            check(
                up_offset.is_finite(),
                field,
                "bad_eject_origin",
                "up_offset must be finite",
            )?;
        }
        EjectOrigin::LocalOffset(v) => {
            check(
                finite_vec(v),
                field,
                "bad_eject_origin",
                "local offset must be finite",
            )?;
        }
    }
    check(
        p.up_speed.is_finite() && p.up_speed >= 0.0,
        field,
        "bad_eject_speed",
        "up_speed must be finite and >= 0",
    )?;
    check(
        p.forward_speed.is_finite(),
        field,
        "bad_eject_speed",
        "forward_speed must be finite",
    )?;
    check(
        p.lateral_speed.is_finite(),
        field,
        "bad_eject_speed",
        "lateral_speed must be finite",
    )?;
    validate_velocity_inheritance(p.inherit_velocity, field)?;
    validate_axis_vec(p.forward_local, field)?;
    validate_axis_vec(p.right_local, field)?;
    Ok(())
}

/// Closed state index produced by [`hatch_mode_def`].
pub const HATCH_STATE_CLOSED: StateId = StateId(0);

/// Open/deployed state index produced by [`hatch_mode_def`].
pub const HATCH_STATE_OPEN: StateId = StateId(1);

/// Parameters for [`hatch_mode_def`], which builds a two-state [`MachineDef`] (closed ↔ open) on
/// [`crate::modes`] (ADR-14258) for an APC hatch, ramp or cockpit canopy.
#[derive(Clone, Debug, PartialEq)]
pub struct HatchModeParams {
    /// Ticks required to open/deploy from closed (`0..=MAX_DURATION`).
    pub open_ticks: u32,
    /// Ticks required to close/pack from open (`0..=MAX_DURATION`).
    pub close_ticks: u32,
    /// Whether the carrier starts open (`HATCH_STATE_OPEN`) instead of closed (`HATCH_STATE_CLOSED`).
    pub start_open: bool,
    /// Collider set while closed.
    pub closed_colliders: ColliderSetId,
    /// Collider set while open.
    pub open_colliders: ColliderSetId,
    /// Mass properties while closed.
    pub closed_mass: MassProps,
    /// Mass properties while open.
    pub open_mass: MassProps,
    /// Overlap handling when swapping to the open collider set.
    pub open_overlap: OverlapRule,
    /// Interruption policy while opening or closing.
    pub interrupts: Interrupts,
    /// Apply point (`BeforeStep` default).
    pub apply_point: ApplyPoint,
}

impl Default for HatchModeParams {
    fn default() -> Self {
        Self {
            open_ticks: 30,
            close_ticks: 20,
            start_open: false,
            closed_colliders: ColliderSetId(1),
            open_colliders: ColliderSetId(2),
            closed_mass: MassProps::point(4000.0),
            open_mass: MassProps::point(4000.0),
            open_overlap: OverlapRule::Defer { max_ticks: 10 },
            interrupts: Interrupts::always(InterruptRule::Reverse),
            apply_point: ApplyPoint::BeforeStep,
        }
    }
}

/// Build a two-state [`MachineDef`] for a carrier hatch/ramp/canopy (`HATCH_STATE_CLOSED` = `0`,
/// `HATCH_STATE_OPEN` = `1`), ready to compile via [`MachineDef::compile`].
#[must_use]
pub fn hatch_mode_def(params: &HatchModeParams) -> MachineDef {
    let mut closed = StateDef::new(params.closed_colliders, params.closed_mass);
    closed.on_enter = 1;
    closed.on_exit = 2;

    let mut open = StateDef::new(params.open_colliders, params.open_mass);
    open.on_enter = 3;
    open.on_exit = 4;

    let initial = if params.start_open {
        HATCH_STATE_OPEN
    } else {
        HATCH_STATE_CLOSED
    };
    let mut def = MachineDef::new(vec![closed, open], initial);
    def.apply_point = params.apply_point;

    let mut open_tx = TransitionDef::new(Some(HATCH_STATE_CLOSED), HATCH_STATE_OPEN, params.open_ticks);
    open_tx.overlap = params.open_overlap;
    open_tx.refused_mid = RefusedMidRule::Reverse;
    open_tx.interrupts = params.interrupts;
    open_tx.mass = MassBlend::Switch(SwitchAt::End);
    def.transitions.push(open_tx);

    let mut close_tx = TransitionDef::new(Some(HATCH_STATE_OPEN), HATCH_STATE_CLOSED, params.close_ticks);
    close_tx.overlap = OverlapRule::Accept { push_out_speed: 2.0 };
    close_tx.interrupts = params.interrupts;
    close_tx.mass = MassBlend::Switch(SwitchAt::End);
    def.transitions.push(close_tx);

    def
}
