// SPDX-License-Identifier: MPL-2.0
//! Simulation-driven sound emitters and event sound hooks (ADR-15931).
//!
//! [`SimEventAudioPlugin`] joins simulation state to data-driven audio cues through
//! [`regia_audio::sim_sounds`]:
//!
//! - **Fire sound emitters** ([`FireSoundEmitter`]): roar level, pitch, and crackle density
//!   follow fire size and air speed across the fire, binding directly to VFX fire parameters
//!   ([`FireVfxBinding::VfxInstance`], [`FireVfxBinding::EffectInputs`], or
//!   [`FireVfxBinding::FireLight`]) or manual parameters.
//! - **Cooling-metal tick emitters** ([`CoolingTickEmitter`]): exponential thermal decay with a
//!   time constant drives a deterministic random Poisson tick stream whose rate and pitch fall
//!   with temperature and stop when cool.
//! - **Simulation event hooks**:
//!   - air wakes past fast moving bodies (`CameraBody`, [`AirWakeSource`], `WindAutoSources`
//!     vehicles, and [`AirWakeEvent`]);
//!   - ambient creature startle responses ([`StartleableCreature`], [`StartleStimulus`],
//!     [`StartleStimulator`], and [`crate::bird::Bird`] integration);
//!   - shock-shake arrivals ([`crate::shock_shake::ShockArrived`]);
//!   - plant limb-bend creaks from [`regia_render::foliage_dynamics::FoliageDynamicsRuntime`]
//!     and [`LimbBendEvent`].
//!
//! All fixed-step emitters and hooks process entities in deterministic entity-bit order and
//! derive variation seeds from `(source_id, step)`, so fixed-step replays produce identical
//! timing and cues.

pub mod emitters;
pub mod hooks;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use regia_app::{App, FixedUpdate, Plugin, PostUpdate, PostUpdateSet};
use regia_audio::sim_sounds::{
    CoolingTickEval, CoolingTickModel, FireSoundEval, FireSoundModel, SIM_EVENT_LOG_LEN, SimEventAudioBank,
    SimEventRecord,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_render::foliage_dynamics::system::update_foliage_dynamics;

use crate::shock_shake::{ShockShakeSchedule, ShockShakeSet};

pub use emitters::{
    CoolingTickEmitter, FireResolveWorld, FireSoundEmitter, FireVfxBinding, local_wind_at,
    resolve_fire_parameters, step_cooling_tick_emitters, step_fire_sound_emitters,
};
pub use hooks::{
    AirWakeEvent, AirWakeSource, CreatureStartleState, CreatureStartled, LimbBendEvent, StartleCause,
    StartleStimulator, StartleStimulus, StartleableCreature, drain_limb_creak_sounds, observe_bird_startles,
    step_air_wake_sounds, step_shock_shake_sounds, step_startle_events, sync_limb_creak_threshold,
};

/// Cumulative counters for [`SimEventAudioPlugin`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimEventAudioStats {
    /// Fixed simulation steps processed.
    pub steps: u64,
    /// Discrete fire crackle events emitted across all fire emitters.
    pub fire_crackles: u64,
    /// Discrete cooling-metal ticks emitted across all cooling emitters.
    pub cooling_ticks: u64,
    /// Air-wake cues triggered.
    pub air_wake_cues: u64,
    /// Creature startle cues triggered.
    pub startle_cues: u64,
    /// Shock-shake arrival cues triggered.
    pub shock_cues: u64,
    /// Plant limb-bend creak cues triggered.
    pub limb_creak_cues: u64,
    /// Total event cues that started an audible voice on the mixer.
    pub voices_started: u64,
    /// Candidate events skipped due to per-step voice caps.
    pub dropped_by_budget: u64,
    /// Candidate events skipped due to cooldowns.
    pub cooled_down: u64,
}

/// Live runtime state and deterministic event log for [`SimEventAudioPlugin`].
#[derive(Resource, Debug, Default)]
pub struct SimEventAudioState {
    pub(crate) step: u64,
    pub(crate) stats: SimEventAudioStats,
    pub(crate) recent: VecDeque<SimEventRecord>,
    pub(crate) fire_models: BTreeMap<Entity, FireSoundModel>,
    pub(crate) fire_prev_pos: BTreeMap<Entity, (Vec3, u64)>,
    pub(crate) cooling_models: BTreeMap<Entity, CoolingTickModel>,
    pub(crate) wake_cooldowns: BTreeMap<u64, u64>,
    pub(crate) wake_prev_pos: BTreeMap<Entity, (Vec3, u64)>,
    pub(crate) startle_cooldowns: BTreeMap<Entity, u64>,
    pub(crate) announced_birds: BTreeSet<Entity>,
    pub(crate) creak_cooldowns: BTreeMap<(u64, u16), u64>,
}

impl SimEventAudioState {
    /// Current fixed simulation step counter.
    #[must_use]
    pub fn step(&self) -> u64 {
        self.step
    }

    /// Cumulative event counters.
    #[must_use]
    pub fn stats(&self) -> SimEventAudioStats {
        self.stats
    }

    /// Bounded recent event history, oldest first.
    pub fn recent(&self) -> impl Iterator<Item = &SimEventRecord> {
        self.recent.iter()
    }

    /// Most recent acoustic evaluation for a live [`FireSoundEmitter`] entity.
    #[must_use]
    pub fn fire_eval(&self, entity: Entity) -> Option<FireSoundEval> {
        self.fire_models.get(&entity).map(FireSoundModel::eval)
    }

    /// Total crackles emitted by a live [`FireSoundEmitter`] entity.
    #[must_use]
    pub fn fire_crackles(&self, entity: Entity) -> u64 {
        self.fire_models
            .get(&entity)
            .map_or(0, FireSoundModel::crackles_fired)
    }

    /// Whether a live [`FireSoundEmitter`] entity currently owns a playing roar loop voice.
    #[must_use]
    pub fn fire_roar_playing(&self, entity: Entity) -> bool {
        self.fire_models
            .get(&entity)
            .is_some_and(|m| m.roar_voice().is_some())
    }

    /// Most recent evaluation for a live [`CoolingTickEmitter`] entity.
    #[must_use]
    pub fn cooling_eval(&self, entity: Entity) -> Option<CoolingTickEval> {
        self.cooling_models.get(&entity).map(CoolingTickModel::eval)
    }

    /// Total ticks emitted by a live [`CoolingTickEmitter`] entity.
    #[must_use]
    pub fn cooling_ticks(&self, entity: Entity) -> u64 {
        self.cooling_models
            .get(&entity)
            .map_or(0, CoolingTickModel::ticks_fired)
    }

    /// Clears the recent event ring and resets cumulative counters without dropping live emitter
    /// voices.
    pub fn reset_stats(&mut self) {
        self.stats = SimEventAudioStats::default();
        self.recent.clear();
    }

    /// Appends one event record to the bounded ring and updates the started-voice counter.
    pub(crate) fn record(&mut self, record: SimEventRecord) {
        if record.started {
            self.stats.voices_started = self.stats.voices_started.saturating_add(1);
        }
        while self.recent.len() >= SIM_EVENT_LOG_LEN {
            self.recent.pop_front();
        }
        self.recent.push_back(record);
    }
}

/// System set for [`SimEventAudioPlugin`]'s fixed-step update chain.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SimEventAudioSet;

/// Advances the fixed-step counter and enables headless shock firing on [`ShockShakeSchedule`] so
/// shock arrival cues fire even without a `CameraDirector`.
fn advance_sim_event_step(
    mut state: ResMut<SimEventAudioState>,
    mut schedule: Option<ResMut<ShockShakeSchedule>>,
) {
    state.step = state.step.saturating_add(1);
    state.stats.steps = state.stats.steps.saturating_add(1);
    if let Some(schedule) = schedule.as_deref_mut() {
        schedule.set_fire_without_director(true);
    }
}

/// Opt-in plugin installing simulation-driven fire emitters, cooling-metal tick emitters, and
/// event sound hooks (air wakes, creature startle, shock shake, and plant limb-bend creaks).
#[derive(Clone, Copy, Debug, Default)]
pub struct SimEventAudioPlugin;

impl Plugin for SimEventAudioPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SimEventAudioBank>()
            .init_resource::<SimEventAudioState>()
            .add_message::<AirWakeEvent>()
            .add_message::<StartleStimulus>()
            .add_message::<CreatureStartled>()
            .add_message::<LimbBendEvent>()
            .add_message::<crate::shock_shake::ShockArrived>()
            .configure_sets(FixedUpdate, SimEventAudioSet.after(ShockShakeSet))
            .add_systems(
                FixedUpdate,
                (
                    advance_sim_event_step,
                    step_fire_sound_emitters,
                    step_cooling_tick_emitters,
                    step_air_wake_sounds,
                    step_shock_shake_sounds,
                    step_startle_events,
                )
                    .chain()
                    .in_set(SimEventAudioSet),
            )
            .add_systems(
                PostUpdate,
                (
                    sync_limb_creak_threshold.before(update_foliage_dynamics),
                    drain_limb_creak_sounds
                        .after(update_foliage_dynamics)
                        .before(PostUpdateSet::AudioSync),
                    observe_bird_startles
                        .after(PostUpdateSet::TransformPropagate)
                        .before(PostUpdateSet::AudioSync),
                ),
            );
    }
}
