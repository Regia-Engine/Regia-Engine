// SPDX-License-Identifier: MPL-2.0
//! Typed hover controllers over shared floor queries (spec 142 § 6).
//!
//! [`crate::hover::step_hover`] selects a law before touching saved state. [`crate::hover::HoverState`] uses
//! [`crate::hover::HoverRules::AxisSpringLaw`]: body-axis acceleration and quadratic drag, a jet, and damped
//! ground and attitude springs. A host implements [`crate::hover::HoverIntegrator`] to retain another law's
//! state representation and exact arithmetic, including [`crate::hover::HoverRules::DetsimLaw`].
//!
//! Every step runs on one thread in the order described by [`crate::hover::HoverParams`]. Ground comes through
//! [`crate::hover::HoverGround`], extending [`crate::query::floor::FloorQuery`]; walls use
//! [`crate::motion::TerrainWallParams`]. The controller reports closing speeds; damage and body
//! response remain the host's responsibility. No solver body receives an impulse here.

mod ground;
mod params;
mod primitives;
mod seam;
mod state;
mod step;
mod tow;

pub use ground::{HoverGround, HoverSample};
pub use params::{HoverClass, HoverParams};
pub use primitives::{
    AxisStep, axis_speed, coast_friction, finite_velocity, ground_spring, jet_accel, quad_drag, spring_accel,
};
pub use seam::{AxisHoverSeamDriver, basis_to_quaternion};
pub use state::{HoverInput, HoverPilot, HoverState};
pub use step::{GroundHit, HoverDiagnostic, HoverOutcome};
pub use tow::{
    BreakReason, CarryPose, GrappleBreak, GrappleError, GrappleLink, GrappleParams, GrapplePose,
    GrappleRotation, carry_follow, grapple_rotation, mass_allows, solve_grapple_tick, wrap_angle,
};

use crate::Mode;

/// The arithmetic law a hover controller runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverRules {
    /// Quadratic body-axis drag, fading jump jets and damped ground/attitude springs.
    AxisSpringLaw,
    /// The deterministic simulation law, supplied by its owning crate without state conversion.
    DetsimLaw,
}

/// Why a hover step was refused before changing its saved state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverError {
    /// The selected law does not match the state's integrator.
    LawMismatch,
    /// A tuning value is outside the finite domain the integrator accepts.
    BadParams,
}

impl HoverError {
    /// Stable machine-readable error code for agent and host reports.
    pub const fn code(self) -> &'static str {
        match self {
            Self::LawMismatch => "hover_law_mismatch",
            Self::BadParams => "hover_bad_params",
        }
    }
}

impl core::fmt::Display for HoverError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for HoverError {}

/// Typed escape hatch for an exact hover law with its own saved state and tuning.
///
/// Implementations keep their persistent fields in [`crate::state::DetState`] and
/// [`crate::StateHash`]. The method must obey the Strict arithmetic contract: deterministic
/// queries, no fused multiply-add, no global mutable state and no worker dispatch.
pub trait HoverIntegrator: crate::state::DetState + crate::StateHash {
    /// Input commands consumed for one tick.
    type Input;
    /// Complete settings passed by the host.
    type Params: crate::state::DetState + crate::StateHash;
    /// Contacts and diagnostics returned by the law.
    type Report;
    /// Law supported by this saved state.
    const LAW: HoverRules;
    /// Mode selected by these settings.
    fn mode(params: &Self::Params) -> Mode;
    /// Integrate once; errors must leave saved state unchanged.
    fn integrate<G: HoverGround + ?Sized>(
        &mut self,
        input: &Self::Input,
        ground: &G,
        params: &Self::Params,
    ) -> Result<Self::Report, HoverError>;
}

/// Run one tick of the selected law, rejecting a law/state mismatch before mutation.
///
/// Strict enters the default IEEE floating-point environment before any query or arithmetic.
/// Fast uses the same operation order. Inputs and tuning are typed by the saved state, so the
/// caller cannot accidentally reinterpret a basis slope as a yaw angle or world Y as altitude.
pub fn step_hover<S: HoverIntegrator, G: HoverGround + ?Sized>(
    state: &mut S,
    input: &S::Input,
    ground: &G,
    params: &S::Params,
    rules: HoverRules,
) -> Result<S::Report, HoverError> {
    if rules != S::LAW {
        return Err(HoverError::LawMismatch);
    }
    let _fp = S::mode(params).enter_step();
    let _span = tracing::trace_span!("hover.step").entered();
    state.integrate(input, ground, params)
}

impl crate::StateHash for HoverRules {
    fn hash_into(&self, m: &mut crate::hash::Mix) {
        let v: u8 = match self {
            Self::AxisSpringLaw => 0,
            Self::DetsimLaw => 1,
        };
        crate::StateHash::hash_into(&v, m);
    }
}
impl crate::state::DetState for HoverRules {
    const STATE_TAG: [u8; 8] = *b"hvrules\0";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut crate::state::DetWriter) {
        w.u8(match self {
            Self::AxisSpringLaw => 0,
            Self::DetsimLaw => 1,
        });
    }
    fn load(r: &mut crate::state::DetReader<'_>) -> Result<Self, crate::state::DetStateError> {
        match r.u8()? {
            0 => Ok(Self::AxisSpringLaw),
            1 => Ok(Self::DetsimLaw),
            _ => Err(crate::state::DetStateError::bad_value("hover rules")),
        }
    }
}

#[cfg(test)]
mod height_probe_tests;
