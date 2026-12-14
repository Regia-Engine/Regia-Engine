// SPDX-License-Identifier: MPL-2.0
//! The response half of collision: generic impulse resolution behind game hooks (ADR-14454).
//!
//! - [`solver`]: [`ResponseParams`], [`PairResponse`], [`ResponseRule`], the default
//!   [`planar_direction`], [`resolve_contact`] and the [`ContactSolver`] seam.
//! - [`hooks`]: [`ContactPolicy`], [`ContactHooks`], [`PairFilter`] and [`NoHooks`].
//! - [`record`]: [`ContactRecord`] and [`ContactImpact`].
//! - [`disc`]: [`DiscPushSolver`], the flat disc push of controller bodies (one [`ContactSolver`]
//!   variant), with its [`DiscPushParams`].
//!
//! [`crate::collide::step::step_contacts`] runs them once per tick.

pub mod disc;
pub mod hooks;
pub mod record;
pub mod solver;

pub use disc::{
    DISC_FEATURE_CRUSH, DISC_FEATURE_PUSH, DiscAllow, DiscBody, DiscFloorRule, DiscPushParams,
    DiscPushSolver, DiscPushStats, DiscRole, DiscWorld, push_disc_events,
};
pub use hooks::{BodyLayers, ContactHooks, ContactPolicy, NoHooks, PairFilter, PairOutcome};
pub use record::{ContactImpact, ContactRecord, sort_records};
pub use solver::{
    ContactQuery, ContactSolver, DirectionFlags, PairResponse, ResponseParams, ResponseRule, StepParams,
    add_impulse, planar_direction, resolve_contact, speed_change,
};
