// SPDX-License-Identifier: MPL-2.0
//! Shared character interface for the existing lockstep movement policy.

pub use regia_phys_core::character::{CharacterPolicy, CharacterPolicy as CharacterStep, StepTick};
pub use regia_phys_core::hash::StateHash;
pub use regia_phys_core::{Mode, PinnedLibm};

use super::{DetMover, WalkerInput, WalkerParams, WalkerReport, WalkerState};
use crate::site_physics::WorldPhysics;

/// World settings and collision queries read by the lockstep walker.
pub struct WalkerContext<'a, M: ?Sized> {
    /// Gravity, atmosphere and low-gravity policy.
    pub world: &'a WorldPhysics,
    /// Character collision queries.
    pub mover: &'a M,
}

impl<M: DetMover + ?Sized> CharacterPolicy<WalkerContext<'_, M>> for WalkerParams {
    type State = WalkerState;
    type Input = WalkerInput;
    type Output = WalkerReport;

    /// Run the existing step unchanged; its pinned provider remains part of its bit contract.
    fn step(
        &self,
        context: &WalkerContext<'_, M>,
        state: &mut WalkerState,
        input: &WalkerInput,
        tick: StepTick<'_>,
    ) -> WalkerReport {
        let _fp = tick.mode.enter_step();
        let _span = tracing::trace_span!("character.legacy_step").entered();
        super::step(self, context.world, context.mover, state, input, tick.dt)
    }
}
