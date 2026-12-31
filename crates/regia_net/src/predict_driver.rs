// SPDX-License-Identifier: MPL-2.0
//! An ECS-free client prediction driver (spec 120 § 9.5, ADR-16136).
//!
//! The game supplies the simulation through [`PredictedSim`]: one tick step `(state, input) ->
//! state`, the comparison that decides whether a prediction matched the server, the error of a
//! mismatch and the pose the renderer draws. [`PredictionDriver`] owns everything else:
//!
//! - a fixed-capacity ring of `(tick, input, predicted state)`, allocated once in
//!   [`PredictionDriver::new`] and reused tick after tick (no allocation per tick for `Copy` or
//!   `clone_from`-reusing states and inputs);
//! - the reconcile of an authoritative state against the prediction for its tick, and the
//!   re-run of every unacknowledged tick after a mismatch, with the inputs the client used;
//! - the rendered correction offset, which keeps the pre-correction pose on screen and decays it
//!   toward the corrected one with the same bit-stable math as the ECS path's `NetVisualOffset`.
//!
//! The rules match the ECS path's reconcile (`predict` module, spec 73 § 6.3): a server state at
//! or below the newest one is not compared again; a mismatch within the resimulation depth counts
//! as a correction; a mismatch deeper than it, or a tick the ring no longer holds, counts as a
//! reset; both move to the server's state and re-run to the client tick while the inputs are held,
//! and a rollback the inputs cannot replay keeps the server's state and snaps the drawn pose.
//!
//! What it leaves to the game: the clock (which tick to predict next, dilation and resyncs), the
//! transport and the input stream to the server.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use glam::{Quat, Vec3};
use thiserror::Error;

pub use crate::input_delay::{
    INPUT_DELAY_CALM_MS, InputDelayController, InputDelayError, InputDelayPolicy, MAX_INPUT_DELAY_TICKS,
};
use crate::play_feel::{PredictionRunState, PredictionStatus, RulesHashState, log_rules_mismatch_once};
use crate::stable_math::{angle_chord2, quat_mul, quat_nlerp, quat_normalize, quat_rot_chord2, stable_pow2};

/// The game's side of a [`PredictionDriver`]: a deterministic tick step and the comparison of a
/// predicted state with the server's.
///
/// `step` must be a pure function of `state`, `tick` and `input` for the prediction to match the
/// server: the same bits in, the same bits out. It takes `&mut self` so the game can keep scratch
/// space and count first-run effects (a sound, a particle) that a re-run must not repeat.
pub trait PredictedSim {
    /// The predicted state of one tick.
    type State: Clone;
    /// The input of one tick. `Default` is the input of a tick the client never captured (the
    /// ticks [`PredictionDriver::catch_up`] runs).
    type Input: Clone + Default;

    /// Advances `state` by one tick, `tick` being the tick it becomes. `first_run` is false when the
    /// driver re-runs a tick after a correction (or catches up): a step fires one-off effects only
    /// on the first run.
    fn step(&mut self, state: &mut Self::State, tick: u64, input: &Self::Input, first_run: bool);

    /// Whether a predicted state counts as equal to the server's state for the same tick. False
    /// rolls the prediction back and re-runs it.
    fn matches(&self, predicted: &Self::State, server: &Self::State) -> bool;

    /// The size of a mismatch, meters (the stats' largest error).
    fn error_m(&self, predicted: &Self::State, server: &Self::State) -> f32;

    /// The pose a state is drawn at. A correction moves the rendered offset by the difference of
    /// the poses before and after it.
    fn pose(&self, state: &Self::State) -> (Vec3, Quat);

    /// A checksum of a state, for a determinism trace (`None` when the game has none).
    fn checksum(&self, _state: &Self::State) -> Option<u64> {
        None
    }
}

/// The settings of a [`PredictionDriver`]. The defaults are the ECS path's defaults at 60 Hz.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriverSettings {
    /// Ticks of inputs and predicted states the ring holds (at least 1). A rollback deeper than
    /// this cannot re-run and snaps.
    pub history_ticks: u32,
    /// The deepest rollback that counts as a correction (spec 120 § 9.4). A deeper one still
    /// re-runs while the inputs are held, and counts as a reset.
    pub resim_depth: u32,
    /// The fixed step, milliseconds: what one [`PredictionDriver::advance_visual`] decays.
    pub step_ms: f64,
    /// Half-life of the rendered correction offset, milliseconds. 0 clears it in one step.
    pub smooth_half_life_ms: f64,
    /// The most the drawn pose moves toward the simulated one per second, meters (ADR-10900). 0,
    /// negative or non-finite turns the cap off.
    pub max_correction_speed_mps: f32,
    /// A correction offset longer than this snaps instead of smoothing, meters.
    pub snap_distance_m: f32,
}

impl Default for DriverSettings {
    fn default() -> Self {
        Self {
            history_ticks: 128,
            resim_depth: 32,
            step_ms: 1000.0 / 60.0,
            smooth_half_life_ms: 40.0,
            max_correction_speed_mps: crate::settings::DEFAULT_MAX_CORRECTION_SPEED_MPS,
            snap_distance_m: 2.0,
        }
    }
}

/// Counters of a [`PredictionDriver`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DriverStats {
    /// Ticks predicted on their first run ([`PredictionDriver::predict`]).
    pub predicted_ticks: u64,
    /// Server states compared with a prediction.
    pub server_states: u64,
    /// Server states that matched the prediction.
    pub confirmed: u64,
    /// Mismatches within the resimulation depth.
    pub corrections: u64,
    /// Rollbacks over the depth, server ticks the ring no longer held, and server states ahead of
    /// the client tick.
    pub resets: u64,
    /// Rollbacks that could not re-run (the inputs were no longer held, or the server was ahead):
    /// the history restarted from the server's state.
    pub cleared: u64,
    /// Server states for a tick older than the newest one already compared (reordered or late).
    pub stale: u64,
    /// Server states for the newest tick already compared (duplicated).
    pub duplicates: u64,
    /// Ticks re-run after rollbacks, in total.
    pub resim_ticks: u64,
    /// Ticks the last rollback re-ran.
    pub resim_ticks_last: u32,
    /// The most ticks one rollback re-ran.
    pub max_resim_ticks: u32,
    /// The largest correction error, meters ([`PredictedSim::error_m`]).
    pub max_error_m: f32,
    /// The pose jump of the last rollback, meters (before smoothing).
    pub last_correction_m: f32,
    /// Rollbacks whose offset snapped (a cleared history, a jump over `snap_distance_m`, or a turn
    /// over 90 degrees).
    pub snaps: u64,
    /// The most the drawn pose moved in one step because of corrections, meters: an offset that
    /// snapped counts whole, a decaying one by what the step took off it.
    pub max_pop_m: f32,
}

/// What [`PredictionDriver::on_server_state`] did with a server state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reconcile {
    /// The driver has not started ([`PredictionDriver::start`]): nothing to compare.
    NotStarted,
    /// The tick is older than the newest server state already compared.
    Stale,
    /// The tick is the newest server state already compared.
    Duplicate,
    /// The prediction for the tick matched.
    Confirmed,
    /// The prediction mismatched within the depth: the driver rolled back and re-ran.
    Corrected {
        /// Ticks re-run.
        resim_ticks: u32,
        /// [`PredictedSim::error_m`] of the mismatch.
        error_m: f32,
    },
    /// A rollback over the depth, a tick the ring no longer held, or a server state ahead of the
    /// client tick.
    Reset {
        /// Ticks re-run (0 when `cleared`).
        resim_ticks: u32,
        /// The inputs could not replay: the history restarted from the server's state.
        cleared: bool,
    },
}

/// The rendered correction offset: the drawn pose is the simulated pose moved by `translation`
/// and turned by `rotation` (the same composition as the ECS path's `NetVisualOffset`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoseOffset {
    /// Translation, meters.
    pub translation: Vec3,
    /// Rotation, applied before the simulated rotation.
    pub rotation: Quat,
}

impl Default for PoseOffset {
    fn default() -> Self {
        Self {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
        }
    }
}

impl PoseOffset {
    /// Whether the offset is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.translation == Vec3::ZERO && self.rotation == Quat::IDENTITY
    }
}

/// One ring slot: the input of `tick` and the state after stepping it.
#[derive(Debug, Clone)]
struct Slot<S, I> {
    tick: u64,
    held: bool,
    input: I,
    state: S,
}

/// One pre-allocated slot for an input stamped for `(client_tick, stamp_tick]` waiting for the
/// delayed present to reach it.
#[derive(Debug, Clone)]
struct PendingInput<I> {
    tick: u64,
    held: bool,
    input: I,
}

/// Capacity of the pending input queue: covers `MAX_INPUT_DELAY_TICKS` (15) plus headroom.
const PENDING_INPUT_CAP: usize = (MAX_INPUT_DELAY_TICKS as usize) + 2;

/// Client prediction without an ECS: see the module documentation.
pub struct PredictionDriver<G: PredictedSim> {
    sim: G,
    settings: DriverSettings,
    ring: Vec<Slot<G::State, G::Input>>,
    /// Inputs already stamped for `(client_tick, stamp_tick]` while input delay is active.
    pending: Vec<PendingInput<G::Input>>,
    /// The state at `client_tick`.
    current: G::State,
    /// The newest predicted present tick `P`.
    client_tick: u64,
    /// The newest stamped input tick `T` (`T >= P`; equals `P` when input delay is 0).
    stamp_tick: u64,
    /// Per-connection input delay policy (off by default; spec 120 addendum A1).
    input_delay_policy: InputDelayPolicy,
    /// Hysteresis controller stepping the active delay `d` one tick at a time.
    input_delay: InputDelayController,
    /// Total reconcile ticks saved by holding the present `d` ticks behind `stamp_tick`.
    resim_ticks_saved: u64,
    /// Consecutive ticks ending at `client_tick` the ring holds (at most its length).
    held: u64,
    started: bool,
    newest_server: Option<u64>,
    confirmed_through: Option<u64>,
    offset: PoseOffset,
    stats: DriverStats,
    /// Policy matching `SessionSettings::predict_on_rules_mismatch` (defaults to `true`, ADR-17195).
    predict_on_rules_mismatch: bool,
    /// Local and host rules/data hashes when reported.
    rules_hashes: Option<RulesHashState>,
    /// Last logged mismatch state so warnings are emitted once per transition.
    logged_rules_state: Option<(u64, u64, PredictionRunState)>,
}

impl<G: PredictedSim> std::fmt::Debug for PredictionDriver<G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PredictionDriver")
            .field("settings", &self.settings)
            .field("client_tick", &self.client_tick)
            .field("stamp_tick", &self.stamp_tick)
            .field("input_delay_policy", &self.input_delay_policy)
            .field("input_delay", &self.input_delay)
            .field("resim_ticks_saved", &self.resim_ticks_saved)
            .field("held", &self.held)
            .field("started", &self.started)
            .field("newest_server", &self.newest_server)
            .field("confirmed_through", &self.confirmed_through)
            .field("offset", &self.offset)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// The most one fixed step of `step_ms` may move the drawn pose toward the simulated one, meters:
/// `speed_mps` times the step (ADR-10900). `None` when the cap is off (`0`, negative or
/// non-finite), and the decay is the plain half-life.
#[must_use]
pub fn max_correction_step_for(speed_mps: f32, step_ms: f64) -> Option<f32> {
    let step = (f64::from(speed_mps) * step_ms / 1000.0) as f32;
    (speed_mps.is_finite() && speed_mps > 0.0 && step.is_finite() && step > 0.0).then_some(step)
}

/// The share of the cap that also bounds each step from below while the cap is on: the half-life's
/// tail is finished at a slow constant speed instead of taking ever smaller steps, so the time a
/// capped correction takes to settle is made up at its end (spec 73 § 13 test 2: 1 m below 1 mm
/// within 400 ms at the defaults, ADR-10900).
const CORRECTION_FLOOR_SHARE: f32 = 0.125;

/// How far one step closes a correction offset of length `len` (ADR-10900): the half-life's
/// `len * (1 - keep)`, held between an eighth of `max_step_m` and `max_step_m` when the cap is on,
/// never more than `len`. With the cap off (`None`) it is the half-life's share alone.
#[must_use]
pub fn correction_step_m(len: f32, keep: f32, max_step_m: Option<f32>) -> f32 {
    let decay = len * (1.0 - keep);
    match max_step_m {
        None => decay,
        // `max` then `min`, not `clamp`: a caller's cap that is not a positive number must not panic.
        Some(cap) => decay.max(cap * CORRECTION_FLOOR_SHARE).min(cap).min(len),
    }
}

/// One step of the translation decay of a correction offset (`keep` is the half-life's factor for
/// one step, `max_step_m` from [`max_correction_step_for`]). The drawn pose moves by
/// [`correction_step_m`] along the offset; with the cap off it is `translation * keep`. Fixed-order
/// IEEE scalar operations only (ADR-4770).
#[must_use]
pub fn decayed_offset(translation: Vec3, keep: f32, max_step_m: Option<f32>) -> Vec3 {
    if max_step_m.is_none() {
        return translation * keep;
    }
    let len = translation.length();
    if len.is_nan() || len <= 0.0 {
        return Vec3::ZERO;
    }
    let step = correction_step_m(len, keep, max_step_m);
    if step >= len {
        return Vec3::ZERO;
    }
    translation * ((len - step) / len)
}

/// The offset to store so that one step of [`decayed_offset`] draws `drawn` (the inverse of the
/// decay, for code that keeps its own smoothing and writes the result into an offset the decay
/// then runs on). `keep` above 0.
#[must_use]
pub fn offset_before_decay(drawn: Vec3, keep: f32, max_step_m: Option<f32>) -> Vec3 {
    let Some(cap) = max_step_m else {
        return drawn / keep;
    };
    let d = drawn.length();
    if d.is_nan() || d <= 0.0 {
        return Vec3::ZERO;
    }
    // `len - correction_step_m(len)` grows with `len` in three pieces: the floor, the half-life,
    // then the cap. Invert the piece `d` falls in.
    let floor = cap * CORRECTION_FLOOR_SHARE;
    let share = 1.0 - keep;
    let len = if share <= 0.0 || d <= floor * keep / share {
        d + floor
    } else if share > 0.0 && d < cap * keep / share {
        d / keep
    } else {
        d + cap
    };
    drawn * (len / d)
}

/// The half-life's keep factor for one step: `2^(-step / half_life)` by the bit-stable polynomial
/// (ADR-4770), 0 when the half-life is not positive.
#[must_use]
pub fn smoothing_keep(step_ms: f64, half_life_ms: f64) -> f32 {
    if half_life_ms > 0.0 {
        stable_pow2(-((step_ms / half_life_ms) as f32))
    } else {
        0.0
    }
}

/// One step of decay of a whole [`PoseOffset`] with the keep factor `keep` and the cap `cap`
/// ([`smoothing_keep`], [`max_correction_step_for`]): the translation by [`decayed_offset`], the
/// rotation by a scalar nlerp toward identity, and an offset under a micrometer and a microradian
/// clears to zero.
#[must_use]
pub fn decayed_pose_offset(o: PoseOffset, keep: f32, cap: Option<f32>) -> PoseOffset {
    if o.is_zero() {
        return o;
    }
    let t = decayed_offset(o.translation, keep, cap);
    let r = quat_nlerp(Quat::IDENTITY, o.rotation, keep);
    if t.length() < 1e-6 && quat_rot_chord2(r, Quat::IDENTITY) < angle_chord2(1e-6) {
        PoseOffset::default()
    } else {
        PoseOffset {
            translation: t,
            rotation: r,
        }
    }
}

impl<G: PredictedSim> PredictionDriver<G> {
    /// A driver for `sim`, holding `settings.history_ticks` ticks (at least 1). `initial` fills
    /// the ring once; nothing is allocated after this.
    pub fn new(sim: G, settings: DriverSettings, initial: G::State) -> Self {
        let cap = settings.history_ticks.max(1) as usize;
        let ring = vec![
            Slot {
                tick: 0,
                held: false,
                input: G::Input::default(),
                state: initial.clone(),
            };
            cap
        ];
        let pending = vec![
            PendingInput {
                tick: 0,
                held: false,
                input: G::Input::default(),
            };
            PENDING_INPUT_CAP
        ];
        Self {
            sim,
            settings,
            ring,
            pending,
            current: initial,
            client_tick: 0,
            stamp_tick: 0,
            input_delay_policy: InputDelayPolicy::off(),
            input_delay: InputDelayController::new(),
            resim_ticks_saved: 0,
            held: 0,
            started: false,
            newest_server: None,
            confirmed_through: None,
            offset: PoseOffset::default(),
            stats: DriverStats::default(),
            predict_on_rules_mismatch: true,
            rules_hashes: None,
            logged_rules_state: None,
        }
    }

    /// Configures whether prediction keeps running on a safe rules/data hash mismatch (builder
    /// form, defaults to `true`, ADR-17195).
    #[must_use]
    pub fn with_predict_on_rules_mismatch(mut self, allow: bool) -> Self {
        self.predict_on_rules_mismatch = allow;
        self.refresh_rules_log();
        self
    }

    /// Sets whether prediction keeps running on a safe rules/data hash mismatch (ADR-17195).
    pub fn set_predict_on_rules_mismatch(&mut self, allow: bool) {
        self.predict_on_rules_mismatch = allow;
        self.refresh_rules_log();
    }

    /// Whether prediction keeps running on a safe rules/data hash mismatch.
    #[must_use]
    pub fn predict_on_rules_mismatch(&self) -> bool {
        self.predict_on_rules_mismatch
    }

    /// Reports local and host gameplay rules/data hashes to the driver (ADR-17195).
    ///
    /// Never turns prediction off silently: logs once with both hashes whenever they differ.
    pub fn set_rules_hashes(&mut self, local_hash: u64, remote_hash: u64, safe_to_predict: bool) {
        self.rules_hashes = Some(RulesHashState {
            local_hash,
            remote_hash,
            safe_to_predict,
        });
        self.refresh_rules_log();
    }

    /// Clears reported rules/data hashes.
    pub fn clear_rules_hashes(&mut self) {
        self.rules_hashes = None;
        self.logged_rules_state = None;
    }

    /// Operational prediction status and reason for HUDs and telemetry (ADR-17195).
    #[must_use]
    pub fn status(&self) -> PredictionStatus {
        PredictionStatus::evaluate(
            true,
            false,
            self.started,
            self.newest_server.is_some(),
            self.rules_hashes,
            self.predict_on_rules_mismatch,
            self.stats.predicted_ticks,
        )
    }

    fn is_disabled_by_rules(&self) -> bool {
        self.rules_hashes
            .and_then(|r| r.disable_reason(self.predict_on_rules_mismatch))
            .is_some()
    }

    fn refresh_rules_log(&mut self) {
        let status = self.status();
        self.logged_rules_state = log_rules_mismatch_once(self.logged_rules_state, &status);
    }

    /// Configures the per-connection input delay policy (builder form; spec 120 addendum A1).
    /// Invalid policies are clamped defensively by [`InputDelayPolicy::target_delay`]; use
    /// [`Self::set_input_delay_policy`] to validate.
    #[must_use]
    pub fn with_input_delay_policy(mut self, policy: InputDelayPolicy) -> Self {
        self.input_delay_policy = policy;
        self
    }

    /// Validates and sets the per-connection input delay policy (spec 120 addendum A1).
    pub fn set_input_delay_policy(&mut self, policy: InputDelayPolicy) -> Result<(), InputDelayError> {
        policy.validate()?;
        self.input_delay_policy = policy;
        Ok(())
    }

    /// The per-connection input delay policy currently configured on this driver.
    pub fn input_delay_policy(&self) -> InputDelayPolicy {
        self.input_delay_policy
    }

    /// The active input delay `d` in ticks (`stamp_tick - client_tick` once settled).
    pub fn input_delay_ticks(&self) -> u8 {
        self.input_delay.current()
    }

    /// The newest input stamp tick `T` (`T >= client_tick`; equals `client_tick` when input delay
    /// is 0).
    pub fn stamp_tick(&self) -> u64 {
        self.stamp_tick
    }

    /// Ticks predicted ahead of the newest compared server tick (`client_tick - newest_server`).
    pub fn predicted_ticks(&self) -> u32 {
        self.newest_server.map_or(0, |s| {
            u32::try_from(self.client_tick.saturating_sub(s)).unwrap_or(u32::MAX)
        })
    }

    /// Total reconcile ticks saved by holding `client_tick` behind `stamp_tick` via input delay.
    pub fn resim_ticks_saved(&self) -> u64 {
        self.resim_ticks_saved
    }

    /// Sets the initial active input delay from `(need_ticks, lead_ticks)` before [`Self::catch_up`]
    /// or the first [`Self::predict`], using the shared [`InputDelayPolicy::target_delay`] rule.
    pub fn set_initial_input_delay(&mut self, need_ticks: u16, lead_ticks: u16) -> u8 {
        let d = self.input_delay_policy.target_delay(need_ticks, lead_ticks);
        self.input_delay.set_initial(d);
        d
    }

    /// Advances the input delay hysteresis controller by one fixed step (`settings.step_ms`) for a
    /// link with `need_ticks` (stamp tick minus newest server tick) and `lead_ticks` (stamp tick
    /// minus server estimate). Returns the active delay `d` in ticks.
    pub fn update_input_delay(&mut self, need_ticks: u16, lead_ticks: u16) -> u8 {
        self.input_delay.step(
            &self.input_delay_policy,
            need_ticks,
            lead_ticks,
            self.settings.step_ms,
            true,
        )
    }

    /// The game's simulation.
    pub fn sim(&self) -> &G {
        &self.sim
    }

    /// The game's simulation, mutable (tuning between ticks).
    pub fn sim_mut(&mut self) -> &mut G {
        &mut self.sim
    }

    /// The settings.
    pub fn settings(&self) -> &DriverSettings {
        &self.settings
    }

    /// The counters.
    pub fn stats(&self) -> &DriverStats {
        &self.stats
    }

    /// Whether [`Self::start`] ran.
    pub fn started(&self) -> bool {
        self.started
    }

    /// The newest predicted tick.
    pub fn client_tick(&self) -> u64 {
        self.client_tick
    }

    /// The newest server tick compared.
    pub fn newest_server(&self) -> Option<u64> {
        self.newest_server
    }

    /// The newest server tick whose prediction matched (or was corrected to).
    pub fn confirmed_through(&self) -> Option<u64> {
        self.confirmed_through
    }

    /// The state at the client tick.
    pub fn state(&self) -> &G::State {
        &self.current
    }

    /// The ticks the ring holds, oldest first: `client_tick - held + 1 ..= client_tick`.
    pub fn held_ticks(&self) -> u64 {
        self.held
    }

    /// The rendered correction offset.
    pub fn visual_offset(&self) -> PoseOffset {
        self.offset
    }

    /// The pose the renderer draws: the simulated pose of the client tick with the correction
    /// offset (translation added, rotation applied first).
    pub fn drawn_pose(&self) -> (Vec3, Quat) {
        let (t, r) = self.sim.pose(&self.current);
        (t + self.offset.translation, quat_mul(self.offset.rotation, r))
    }

    /// The held prediction for `tick` (the newest run of it), if the ring still has it.
    pub fn predicted(&self, tick: u64) -> Option<&G::State> {
        self.slot(tick).map(|s| &s.state)
    }

    /// Rewinds to `tick` with `authoritative` state and replays `tick + 1 ..= client_tick` using
    /// the stored inputs in the ring, without modifying `newest_server` or visual offsets.
    ///
    /// Returns `Some(replayed_ticks)` when `tick` and the inputs through `client_tick` are held in
    /// the ring; `None` if the driver has not started, `tick > client_tick`, or `client_tick - tick`
    /// exceeds the held window.
    pub fn replay_from(&mut self, tick: u64, authoritative: &G::State) -> Option<u32> {
        self.slot(tick)?;
        let need = self.client_tick - tick;
        self.current.clone_from(authoritative);
        self.store(tick, None);
        for offset in 1..=need {
            let t = tick + offset;
            let i = self.index(t);
            let input = std::mem::take(&mut self.ring[i].input);
            self.sim.step(&mut self.current, t, &input, false);
            self.ring[i].input = input;
            self.store(t, None);
        }
        Some(u32::try_from(need).unwrap_or(u32::MAX))
    }

    /// The held input of `tick`, if the ring or delayed input queue still has it.
    pub fn input(&self, tick: u64) -> Option<&G::Input> {
        self.slot(tick)
            .map(|s| &s.input)
            .or_else(|| self.pending_slot(tick).map(|p| &p.input))
    }

    /// [`PredictedSim::checksum`] of the held prediction for `tick`.
    pub fn checksum(&self, tick: u64) -> Option<u64> {
        self.predicted(tick).and_then(|s| self.sim.checksum(s))
    }

    fn index(&self, tick: u64) -> usize {
        (tick % self.ring.len() as u64) as usize
    }

    fn pending_index(&self, tick: u64) -> usize {
        (tick % self.pending.len() as u64) as usize
    }

    fn pending_slot(&self, tick: u64) -> Option<&PendingInput<G::Input>> {
        if !self.started || tick <= self.client_tick || tick > self.stamp_tick {
            return None;
        }
        let p = &self.pending[self.pending_index(tick)];
        (p.held && p.tick == tick).then_some(p)
    }

    fn store_pending(&mut self, tick: u64, input: &G::Input) {
        let i = self.pending_index(tick);
        let slot = &mut self.pending[i];
        slot.tick = tick;
        slot.held = true;
        slot.input.clone_from(input);
    }

    fn slot(&self, tick: u64) -> Option<&Slot<G::State, G::Input>> {
        if !self.started || tick > self.client_tick || self.client_tick - tick >= self.held {
            return None;
        }
        let s = &self.ring[self.index(tick)];
        (s.held && s.tick == tick).then_some(s)
    }

    /// Stores `current` as the state of `tick` with `input` (a first run, a re-run keeps the input).
    fn store(&mut self, tick: u64, input: Option<&G::Input>) {
        let i = self.index(tick);
        let slot = &mut self.ring[i];
        if let Some(input) = input {
            slot.input.clone_from(input);
        } else if slot.tick != tick || !slot.held {
            // A server tick the ring did not hold: its input is unknown.
            slot.input = G::Input::default();
        }
        slot.tick = tick;
        slot.held = true;
        slot.state.clone_from(&self.current);
    }

    /// Starts (or restarts) the prediction from the server's `state` at `tick`: the ring holds that
    /// tick alone, the client tick and stamp tick are `tick`, and the rendered offset clears.
    pub fn start(&mut self, tick: u64, state: &G::State) {
        self.started = true;
        self.current.clone_from(state);
        self.client_tick = tick;
        self.stamp_tick = tick;
        for s in &mut self.ring {
            s.held = false;
        }
        for p in &mut self.pending {
            p.held = false;
        }
        self.store(tick, None);
        self.held = 1;
        self.newest_server = Some(tick);
        self.confirmed_through = Some(tick);
        self.offset = PoseOffset::default();
        self.refresh_rules_log();
    }

    /// Applies an authoritative spawn placement or teleport at `tick` without counting a
    /// misprediction correction, snap, or pop (ADR-17195).
    ///
    /// If prediction is active and `tick < self.client_tick` while the client still holds inputs
    /// for `(tick, client_tick]`, re-runs those inputs from the teleported state so movement stays
    /// responsive; otherwise rebases the ring cleanly at `tick`.
    pub fn on_server_teleport(&mut self, tick: u64, state: &G::State) {
        self.offset = PoseOffset::default();
        if !self.started || self.is_disabled_by_rules() {
            self.start(tick, state);
            return;
        }
        if self.newest_server.is_some_and(|n| tick < n) {
            return;
        }
        self.newest_server = Some(tick);
        self.confirmed_through = Some(tick);
        let need = self.client_tick.saturating_sub(tick);
        if tick > self.client_tick || need > self.held {
            let at = tick.max(self.client_tick);
            self.current.clone_from(state);
            for s in &mut self.ring {
                s.held = false;
            }
            self.client_tick = at;
            self.stamp_tick = self.stamp_tick.max(at);
            for p in &mut self.pending {
                if p.tick <= at {
                    p.held = false;
                }
            }
            self.store(at, None);
            self.held = 1;
            return;
        }
        self.current.clone_from(state);
        let len = self.ring.len() as u64;
        if need < len {
            self.store(tick, None);
            self.held = self.held.max(need + 1).min(len);
        }
        // Counted from the tick before: `tick` can be the last one there is.
        for before in tick..self.client_tick {
            let t = before + 1;
            let i = self.index(t);
            let input = std::mem::take(&mut self.ring[i].input);
            self.sim.step(&mut self.current, t, &input, false);
            self.ring[i].input = input;
            self.store(t, None);
        }
    }

    /// Runs the ticks after the client tick through `to` (minus the active input delay `d`) with
    /// the default input, as re-runs (no first-run effects): the ticks between the server's state
    /// and the client's lead when the prediction starts, before the client captured any input (the
    /// ECS path's start does the same). Any remaining `(to - d, to]` ticks are queued as default
    /// inputs so `stamp_tick` reaches `to`. Returns the ticks simulated.
    pub fn catch_up(&mut self, to: u64) -> u64 {
        if !self.started || to <= self.stamp_tick || self.is_disabled_by_rules() {
            return 0;
        }
        let input = G::Input::default();
        let d = u64::from(self.input_delay.current());
        self.stamp_tick = to;
        let present_to = to.saturating_sub(d).max(self.client_tick);
        let from = self.client_tick;
        for tick in from + 1..=present_to {
            self.sim.step(&mut self.current, tick, &input, false);
            self.client_tick = tick;
            self.store(tick, Some(&input));
            self.held = (self.held + 1).min(self.ring.len() as u64);
        }
        for before in present_to..to {
            self.store_pending(before + 1, &input);
        }
        present_to - from
    }

    /// Stamps `input` for the next input tick (`stamp_tick + 1`) and advances the predicted
    /// present `client_tick` to `stamp_tick - d` (a first run for each advanced tick). Returns the
    /// newest predicted present tick (`client_tick`). Before [`Self::start`] nothing runs and the
    /// client tick is returned unchanged, and so it is once the stamp stands at the last tick there is
    /// (`u64::MAX`, which only a server can name).
    pub fn predict(&mut self, input: &G::Input) -> u64 {
        if !self.started || self.is_disabled_by_rules() {
            self.refresh_rules_log();
            return self.client_tick;
        }
        let d = u64::from(self.input_delay.current());
        if d == 0 && self.stamp_tick == self.client_tick {
            let Some(tick) = self.client_tick.checked_add(1) else {
                return self.client_tick;
            };
            self.sim.step(&mut self.current, tick, input, true);
            self.client_tick = tick;
            self.stamp_tick = tick;
            self.store(tick, Some(input));
            self.held = (self.held + 1).min(self.ring.len() as u64);
            self.stats.predicted_ticks += 1;
            return tick;
        }
        let Some(new_stamp) = self.stamp_tick.checked_add(1) else {
            return self.client_tick;
        };
        self.stamp_tick = new_stamp;
        self.store_pending(new_stamp, input);
        let target_present = new_stamp.saturating_sub(d).max(self.client_tick);
        while self.client_tick < target_present {
            let next_p = self.client_tick + 1;
            let pi = self.pending_index(next_p);
            let mut slot_input = G::Input::default();
            let has_pending = self.pending[pi].held && self.pending[pi].tick == next_p;
            if has_pending {
                std::mem::swap(&mut slot_input, &mut self.pending[pi].input);
                self.pending[pi].held = false;
            }
            self.sim.step(&mut self.current, next_p, &slot_input, true);
            self.client_tick = next_p;
            self.store(next_p, Some(&slot_input));
            if has_pending {
                // Swap back so `pending[pi]` keeps any heap buffer capacity for future ticks.
                std::mem::swap(&mut slot_input, &mut self.pending[pi].input);
            }
            self.held = (self.held + 1).min(self.ring.len() as u64);
            self.stats.predicted_ticks += 1;
        }
        self.client_tick
    }

    /// Compares the server's `state` for `tick` with the prediction for that tick. A mismatch (or a
    /// tick the ring no longer holds) moves to the server's state and re-runs every held tick after
    /// it with the client's inputs, and the rendered offset takes the pose jump.
    pub fn on_server_state(&mut self, tick: u64, state: &G::State) -> Reconcile {
        let _span = tracing::trace_span!("net_driver_reconcile").entered();
        if !self.started {
            return Reconcile::NotStarted;
        }
        if self.is_disabled_by_rules() {
            self.refresh_rules_log();
            if self.newest_server.is_none_or(|n| tick > n) {
                self.newest_server = Some(tick);
                self.confirmed_through = Some(tick);
                self.current.clone_from(state);
                self.client_tick = tick;
                self.stamp_tick = self.stamp_tick.max(tick);
                self.offset = PoseOffset::default();
                self.stats.server_states += 1;
            }
            return Reconcile::NotStarted;
        }
        if let Some(n) = self.newest_server {
            if tick < n {
                self.stats.stale += 1;
                return Reconcile::Stale;
            }
            if tick == n {
                self.stats.duplicates += 1;
                return Reconcile::Duplicate;
            }
        }
        self.newest_server = Some(tick);
        self.stats.server_states += 1;
        let mut reset = tick > self.client_tick;
        let mut mismatch = false;
        let mut error = 0.0f32;
        match self.slot(tick) {
            Some(slot) => {
                if !self.sim.matches(&slot.state, state) {
                    mismatch = true;
                    error = self.sim.error_m(&slot.state, state);
                }
            }
            None => reset = true,
        }
        if !mismatch && !reset {
            self.stats.confirmed += 1;
            self.confirmed_through = Some(tick);
            return Reconcile::Confirmed;
        }
        self.rollback(tick, state, mismatch, error)
    }

    fn rollback(&mut self, tick: u64, state: &G::State, mismatch: bool, error: f32) -> Reconcile {
        let _span = tracing::trace_span!("net_driver_resim").entered();
        let (pre_t, pre_r) = self.sim.pose(&self.current);
        let need = self.client_tick.saturating_sub(tick);
        // The inputs of `tick + 1 ..= client_tick` are held while `need` is within the held run.
        let cleared = tick > self.client_tick || need > self.held;
        let over_cap = cleared || need > u64::from(self.settings.resim_depth);
        if mismatch && !over_cap {
            self.stats.corrections += 1;
            self.stats.max_error_m = self.stats.max_error_m.max(error);
        } else {
            self.stats.resets += 1;
        }
        let resim = if cleared {
            self.stats.cleared += 1;
            // The server's state stands for the client tick (or the server's, when it is ahead):
            // the history restarts from it, and the drawn pose snaps.
            let at = tick.max(self.client_tick);
            self.current.clone_from(state);
            for s in &mut self.ring {
                s.held = false;
            }
            self.client_tick = at;
            self.stamp_tick = self.stamp_tick.max(at);
            for p in &mut self.pending {
                if p.tick <= at {
                    p.held = false;
                }
            }
            self.store(at, None);
            self.held = 1;
            0
        } else {
            self.current.clone_from(state);
            // With the whole ring held, the slot of `tick` is the client tick's: it is not stored.
            let len = self.ring.len() as u64;
            if need < len {
                self.store(tick, None);
                self.held = self.held.max(need + 1).min(len);
            }
            for before in tick..self.client_tick {
                let t = before + 1;
                let i = self.index(t);
                // Moved out and back so the step borrows the input while `current` is mutable.
                let input = std::mem::take(&mut self.ring[i].input);
                self.sim.step(&mut self.current, t, &input, false);
                self.ring[i].input = input;
                self.store(t, None);
            }
            self.resim_ticks_saved += self.stamp_tick.saturating_sub(self.client_tick);
            need
        };
        self.confirmed_through = Some(tick);
        let resim32 = u32::try_from(resim).unwrap_or(u32::MAX);
        self.stats.resim_ticks += resim;
        self.stats.resim_ticks_last = resim32;
        self.stats.max_resim_ticks = self.stats.max_resim_ticks.max(resim32);
        // The rendered pose keeps the pre-correction pose and decays to the corrected one; a
        // cleared history, a jump over the snap distance or a turn over 90 degrees snaps.
        let (post_t, post_r) = self.sim.pose(&self.current);
        let jump = pre_t - post_t;
        self.stats.last_correction_m = jump.length();
        let mut o = self.offset;
        o.translation += jump;
        o.rotation = quat_normalize(quat_mul(quat_mul(pre_r, post_r.conjugate()), o.rotation));
        let snap = cleared
            || o.translation.length() > self.settings.snap_distance_m
            || quat_rot_chord2(o.rotation, Quat::IDENTITY) > angle_chord2(std::f32::consts::FRAC_PI_2);
        if snap {
            if !o.is_zero() {
                self.stats.snaps += 1;
                self.stats.max_pop_m = self.stats.max_pop_m.max(o.translation.length());
            }
            o = PoseOffset::default();
        }
        self.offset = o;
        if mismatch && !over_cap {
            Reconcile::Corrected {
                resim_ticks: resim32,
                error_m: error,
            }
        } else {
            Reconcile::Reset {
                resim_ticks: resim32,
                cleared,
            }
        }
    }

    /// Decays the rendered correction offset by one fixed step ([`DriverSettings::step_ms`]): the
    /// game calls it once per fixed step, after the step's ticks.
    pub fn advance_visual(&mut self) {
        if self.offset.is_zero() {
            return;
        }
        let keep = smoothing_keep(self.settings.step_ms, self.settings.smooth_half_life_ms);
        // A half-life of 0 is no smoothing (the offset clears in one step): nothing to slow.
        let cap = if keep > 0.0 {
            max_correction_step_for(self.settings.max_correction_speed_mps, self.settings.step_ms)
        } else {
            None
        };
        let before = self.offset.translation;
        self.offset = decayed_pose_offset(self.offset, keep, cap);
        let moved = (before - self.offset.translation).length();
        self.stats.max_pop_m = self.stats.max_pop_m.max(moved);
    }
}

// ---- pushed-prop prediction set policy and selection (ADR-16963) --------------------------------

/// Hard upper bound on simultaneously predicted props per client (`net.set_body_prediction`).
pub const MAX_BODY_PREDICTION_CAP: u32 = 256;
/// Hard upper bound on contact-graph propagation depth (`net.set_body_prediction`).
pub const MAX_BODY_PREDICTION_DEPTH: u32 = 8;
/// Hard upper bound on quiet ticks before a predicted prop returns to a proxy.
pub const MAX_BODY_PREDICTION_QUIET_TICKS: u32 = 600;
/// Default simultaneous predicted-prop cap per client.
pub const DEFAULT_BODY_PREDICTION_CAP: u32 = 16;
/// Default contact-graph propagation depth (0 = direct hit, 1 = neighbor, 2 = third prop in stack).
pub const DEFAULT_BODY_PREDICTION_DEPTH: u32 = 2;
/// Default consecutive quiet ticks before leaving the prediction set.
pub const DEFAULT_BODY_PREDICTION_QUIET_TICKS: u32 = 20;

/// Policy controlling which touched props enter a client's local prediction set (spec 73 § 6.5,
/// ADR-16963).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyPredictionPolicy {
    /// Maximum number of props predicted simultaneously on this client (`0..=256`, default `16`).
    /// `0` disables client pushed-prop prediction globally.
    pub cap: u32,
    /// Maximum contact-graph hop depth from a locally controlled character or vehicle (`0..=8`,
    /// default `2`).
    pub depth: u32,
    /// Consecutive quiet ticks (no active pusher contact and body below rest speed) before a
    /// predicted prop returns to a kinematic proxy (`1..=600`, default `20`).
    pub quiet_ticks: u32,
}

impl Default for BodyPredictionPolicy {
    fn default() -> Self {
        Self {
            cap: DEFAULT_BODY_PREDICTION_CAP,
            depth: DEFAULT_BODY_PREDICTION_DEPTH,
            quiet_ticks: DEFAULT_BODY_PREDICTION_QUIET_TICKS,
        }
    }
}

impl BodyPredictionPolicy {
    /// Policy with client pushed-prop prediction globally disabled (`cap == 0`).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            cap: 0,
            depth: DEFAULT_BODY_PREDICTION_DEPTH,
            quiet_ticks: DEFAULT_BODY_PREDICTION_QUIET_TICKS,
        }
    }

    /// Validates every field against the documented bounds.
    pub fn validate(&self) -> Result<(), BodyPredictionPolicyError> {
        if self.cap > MAX_BODY_PREDICTION_CAP {
            return Err(BodyPredictionPolicyError::CapOutOfRange {
                found: self.cap,
                max: MAX_BODY_PREDICTION_CAP,
            });
        }
        if self.depth > MAX_BODY_PREDICTION_DEPTH {
            return Err(BodyPredictionPolicyError::DepthOutOfRange {
                found: self.depth,
                max: MAX_BODY_PREDICTION_DEPTH,
            });
        }
        if self.quiet_ticks == 0 || self.quiet_ticks > MAX_BODY_PREDICTION_QUIET_TICKS {
            return Err(BodyPredictionPolicyError::QuietTicksOutOfRange {
                found: self.quiet_ticks,
                max: MAX_BODY_PREDICTION_QUIET_TICKS,
            });
        }
        Ok(())
    }
}

/// Why a [`BodyPredictionPolicy`] was rejected (`net_body_prediction_out_of_range`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BodyPredictionPolicyError {
    /// `cap` exceeds [`MAX_BODY_PREDICTION_CAP`].
    #[error("body prediction cap {found} exceeds maximum {max}")]
    CapOutOfRange {
        /// Value supplied.
        found: u32,
        /// Inclusive upper bound.
        max: u32,
    },
    /// `depth` exceeds [`MAX_BODY_PREDICTION_DEPTH`].
    #[error("body prediction depth {found} exceeds maximum {max}")]
    DepthOutOfRange {
        /// Value supplied.
        found: u32,
        /// Inclusive upper bound.
        max: u32,
    },
    /// `quiet_ticks` is zero or exceeds [`MAX_BODY_PREDICTION_QUIET_TICKS`].
    #[error("body prediction quiet_ticks {found} must be in 1..={max}")]
    QuietTicksOutOfRange {
        /// Value supplied.
        found: u32,
        /// Inclusive upper bound.
        max: u32,
    },
}

impl BodyPredictionPolicyError {
    /// Stable lowercase agent-protocol error reason (`book/agents/net-bodies.md`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "net_body_prediction_out_of_range"
    }
}

/// Why a touched or neighbor prop was not admitted into (or was evicted from) the client's
/// prediction set (reported per prop by `net.bodies`, ADR-16963).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BodyPredictionRefusal {
    /// Prop did not opt in (`ReplicatedBody::predict == false`).
    OptOut,
    /// Client prop prediction is disabled (`cap == 0`).
    Disabled,
    /// Past the client's hard cost cap; farthest props fall back to proxies.
    CapExceeded,
    /// Contact graph hop depth exceeded [`BodyPredictionPolicy::depth`].
    DepthExceeded,
    /// Prop has no supported collider shape for client prediction.
    NoShape,
}

impl BodyPredictionRefusal {
    /// Stable lowercase machine code for logs and `net.bodies`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OptOut => "opt_out",
            Self::Disabled => "disabled",
            Self::CapExceeded => "cap_exceeded",
            Self::DepthExceeded => "depth_exceeded",
            Self::NoShape => "no_shape",
        }
    }
}

/// Per-prop membership state while inside the client's prediction set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodySetMember {
    /// Consecutive ticks this prop has been in the prediction set (starts at 1 on entry).
    pub ticks_in_set: u32,
    /// Consecutive quiet ticks accumulated without active pusher contact.
    pub quiet_ticks: u32,
    /// Contact-graph hop depth from the local pusher when admitted or refreshed.
    pub depth: u32,
}

/// Input candidate describing one opt-in replicated prop on the current tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyPredictionCandidate {
    /// Deterministic identifier (e.g. `Entity::to_bits()`).
    pub id: u64,
    /// Squared distance from the nearest locally controlled pusher (meters squared).
    pub dist_sq: f32,
    /// True when touched or pre-swept by a locally controlled character or vehicle this tick.
    pub direct_touched: bool,
    /// True when the prop's simulated speeds are below the quiet threshold.
    pub is_quiet: bool,
}

/// Deterministic output of [`select_body_prediction_set`] for one tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodySetSelection {
    /// Updated membership map for the next step (at most `policy.cap` entries).
    pub members: BTreeMap<u64, BodySetMember>,
    /// Props newly entering the prediction set this tick (ascending id order).
    pub entered: Vec<u64>,
    /// Props leaving the prediction set this tick (ascending id order).
    pub left: Vec<u64>,
    /// Props refused this tick and the reason for each.
    pub refused: BTreeMap<u64, BodyPredictionRefusal>,
}

/// Selects the next tick's client prop prediction set deterministically (ADR-16963).
///
/// Direct pusher contacts seed breadth-first expansion over `edges` up to `policy.depth`. Existing
/// members not refreshed by a pusher remain until `policy.quiet_ticks` consecutive quiet ticks
/// elapse. When more than `policy.cap` props qualify, the closest `policy.cap` props to the local
/// pusher are kept (ties broken by depth then `id`), and the farthest return to proxies with
/// [`BodyPredictionRefusal::CapExceeded`].
#[must_use]
pub fn select_body_prediction_set(
    policy: &BodyPredictionPolicy,
    existing: &BTreeMap<u64, BodySetMember>,
    candidates: &[BodyPredictionCandidate],
    edges: &[(u64, u64)],
    opt_out_touched: &[u64],
    no_shape_touched: &[u64],
) -> BodySetSelection {
    let mut out = BodySetSelection::default();
    for &id in opt_out_touched {
        out.refused.insert(id, BodyPredictionRefusal::OptOut);
    }
    for &id in no_shape_touched {
        out.refused.entry(id).or_insert(BodyPredictionRefusal::NoShape);
    }

    let mut cand_map: BTreeMap<u64, BodyPredictionCandidate> = BTreeMap::new();
    for &c in candidates {
        let dist_sq = if c.dist_sq.is_finite() && c.dist_sq >= 0.0 {
            c.dist_sq
        } else {
            f32::MAX
        };
        cand_map.insert(c.id, BodyPredictionCandidate { dist_sq, ..c });
    }

    if policy.cap == 0 {
        for (&id, c) in &cand_map {
            if c.direct_touched {
                out.refused.insert(id, BodyPredictionRefusal::Disabled);
            }
        }
        out.left.extend(existing.keys().copied());
        return out;
    }

    let mut adj: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for &(a, b) in edges {
        if a != b && cand_map.contains_key(&a) && cand_map.contains_key(&b) {
            adj.entry(a).or_default().push(b);
            adj.entry(b).or_default().push(a);
        }
    }
    for neighbors in adj.values_mut() {
        neighbors.sort_unstable();
        neighbors.dedup();
    }

    // BFS from directly touched props up to `policy.depth`.
    let mut reached_depth: BTreeMap<u64, u32> = BTreeMap::new();
    let mut depth_exceeded: BTreeSet<u64> = BTreeSet::new();
    let mut queue: VecDeque<(u64, u32)> = VecDeque::new();
    for (&id, c) in &cand_map {
        if c.direct_touched {
            reached_depth.insert(id, 0);
            queue.push_back((id, 0));
        }
    }
    while let Some((node, d)) = queue.pop_front() {
        if let Some(neighbors) = adj.get(&node) {
            for &next in neighbors {
                if d < policy.depth {
                    if let Entry::Vacant(slot) = reached_depth.entry(next) {
                        slot.insert(d + 1);
                        queue.push_back((next, d + 1));
                    }
                } else if !reached_depth.contains_key(&next) {
                    depth_exceeded.insert(next);
                }
            }
        }
    }

    // Also keep non-quiet coasting props (and neighbors within depth of non-quiet coasting props)
    // coherent so a released stack stays in the set until it settles.
    let mut coasting: BTreeMap<u64, BodySetMember> = BTreeMap::new();
    for (&id, &prev) in existing {
        if reached_depth.contains_key(&id) {
            continue;
        }
        let Some(c) = cand_map.get(&id) else {
            continue;
        };
        let next_quiet = if c.is_quiet {
            prev.quiet_ticks.saturating_add(1)
        } else {
            0
        };
        if next_quiet < policy.quiet_ticks {
            coasting.insert(
                id,
                BodySetMember {
                    ticks_in_set: prev.ticks_in_set.saturating_add(1),
                    quiet_ticks: next_quiet,
                    depth: prev.depth.min(policy.depth),
                },
            );
        }
    }

    // Build ranked list of all qualifying props.
    struct Ranked {
        id: u64,
        dist_sq: f32,
        depth: u32,
        member: BodySetMember,
    }
    let mut ranked: Vec<Ranked> = Vec::with_capacity(reached_depth.len() + coasting.len());
    for (&id, &d) in &reached_depth {
        let c = cand_map[&id];
        let ticks_in_set = existing
            .get(&id)
            .map_or(1, |prev| prev.ticks_in_set.saturating_add(1));
        ranked.push(Ranked {
            id,
            dist_sq: c.dist_sq,
            depth: d,
            member: BodySetMember {
                ticks_in_set,
                quiet_ticks: 0,
                depth: d,
            },
        });
    }
    for (&id, &member) in &coasting {
        let c = cand_map[&id];
        ranked.push(Ranked {
            id,
            dist_sq: c.dist_sq,
            depth: member.depth,
            member,
        });
    }

    ranked.sort_by(|a, b| {
        a.dist_sq
            .total_cmp(&b.dist_sq)
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.id.cmp(&b.id))
    });

    let cap = policy.cap as usize;
    for (idx, item) in ranked.into_iter().enumerate() {
        if idx < cap {
            out.members.insert(item.id, item.member);
        } else {
            out.refused.insert(item.id, BodyPredictionRefusal::CapExceeded);
        }
    }
    for id in depth_exceeded {
        if !out.members.contains_key(&id) {
            out.refused
                .entry(id)
                .or_insert(BodyPredictionRefusal::DepthExceeded);
        }
    }

    for &id in out.members.keys() {
        if !existing.contains_key(&id) {
            out.entered.push(id);
        }
    }
    for &id in existing.keys() {
        if !out.members.contains_key(&id) {
            out.left.push(id);
        }
    }
    out
}

#[cfg(test)]
mod tests;
