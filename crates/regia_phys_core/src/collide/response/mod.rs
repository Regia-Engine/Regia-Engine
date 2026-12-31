// SPDX-License-Identifier: MPL-2.0
//! The response half of collision: generic impulse resolution behind game hooks (ADR-14454).
//!
//! - [`solver`]: [`ResponseParams`], [`PairResponse`], [`ResponseRule`], the default
//!   [`planar_direction`], [`resolve_contact`] and the [`ContactSolver`] seam.
//! - [`hooks`]: [`ContactPolicy`], [`ContactHooks`], [`PairFilter`] and [`NoHooks`].
//! - [`record`]: [`ContactRecord`] and [`ContactImpact`].
//! - [`retention`]: [`ContactRetention`], the candidate list of [`ContactHooks::select_contacts`]
//!   and [`HeldRestore`].
//! - [`disc`]: [`DiscPushSolver`], the flat disc push of controller bodies (one [`ContactSolver`]
//!   variant), with its [`DiscPushParams`].
//! - [`hull_sat`]: [`HullSatSolver`], the face-only convex-hull SAT [`ContactSolver`] with
//!   translation sweeps, vertical landing classification, repeated-hit relief, and parameterized
//!   impact damage for rams, foot hits, terrain hits, and hard landings (ADR-15577).
//!
//! [`crate::collide::step::step_contacts`] runs them once per tick.

pub mod disc;
pub mod hooks;
pub mod hull_sat;
pub mod record;
pub mod retention;
pub mod solver;

pub use disc::{
    DISC_FEATURE_CRUSH, DISC_FEATURE_PUSH, DiscAllow, DiscBody, DiscFloorRule, DiscPushParams,
    DiscPushSolver, DiscPushStats, DiscRole, DiscWorld, push_disc_events,
};
pub use hooks::{BodyLayers, ContactHooks, ContactPolicy, NoHooks, PairFilter, PairOutcome};
pub use hull_sat::{
    GroundImpactKind, HeadOnCone, HullSatAllow, HullSatBody, HullSatDamage, HullSatMeta, HullSatParams,
    HullSatSolver, HullSatStats, HullSatWorld, ImpactDamageCurve, ImpactDamageKind, ImpactDamageMass,
    ImpactDamageParams, ImpactStats, PairMaterial, RecentRelief,
};
pub use record::{ContactImpact, ContactRecord, sort_records};
pub use retention::{ContactCandidate, ContactRetention, HeldRestore};
pub use solver::{
    ContactQuery, ContactSolver, DirectionFlags, PairResponse, ResponseParams, ResponseRule, StepParams,
    add_impulse, planar_direction, resolve_contact, speed_change,
};
