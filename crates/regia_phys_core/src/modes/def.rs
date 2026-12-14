// SPDX-License-Identifier: MPL-2.0
//! The data a mode machine runs: states, transitions, rules, and the checked [`ModeProgram`].

use std::fmt;

use crate::constants::LINEAR_SLOP;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Mat3, Vec3};

/// A state's index in [`MachineDef::states`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct StateId(pub u16);

/// A game hook's id, passed back to [`super::ModeHooks`] so one hook object serves many rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct HookId(pub u16);

/// A collider set the world knows by id (a list of shapes it adds and removes as one).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct ColliderSetId(pub u32);

/// A movement model the world knows by id (rigid solve, a controller, a hover model, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct MovementModelId(pub u32);

/// How the world moves the body in a state. Moving a body between the solver and a controller is the
/// world's business; the machine only names the type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum MotionType {
    /// Solved: forces, contacts and mass.
    Dynamic,
    /// Moved by velocity the game sets; pushes dynamic bodies, is not pushed.
    Kinematic,
    /// Does not move.
    Static,
    /// Moved by a character or vehicle controller.
    Controller,
}

/// A collision filter: two shapes collide when each one's category meets the other's mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Filter {
    /// The bits this shape is.
    pub category: u64,
    /// The bits this shape collides with.
    pub mask: u64,
}

impl Filter {
    /// Category 1, collides with everything.
    pub const DEFAULT: Self = Self {
        category: 1,
        mask: u64::MAX,
    };
}

/// Mass properties: total mass, centre of mass in body space, and the inertia tensor about that
/// centre in body axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MassProps {
    /// Mass in kilograms (0 for a body the solver does not move).
    pub mass: f32,
    /// Centre of mass in body space.
    pub center: Vec3,
    /// Inertia tensor about `center`, body axes.
    pub inertia: Mat3,
}

impl MassProps {
    /// `mass` at the body origin with zero inertia.
    pub const fn point(mass: f32) -> Self {
        Self {
            mass,
            center: Vec3::ZERO,
            inertia: Mat3::ZERO,
        }
    }

    fn is_valid(&self) -> bool {
        let m = &self.inertia;
        self.mass.is_finite()
            && self.mass >= 0.0
            && self.center.is_finite()
            && m.cx.is_finite()
            && m.cy.is_finite()
            && m.cz.is_finite()
    }
}

impl StateHash for MassProps {
    fn hash_into(&self, mix: &mut Mix) {
        self.mass.hash_into(mix);
        self.center.hash_into(mix);
        self.inertia.hash_into(mix);
    }
}

/// One state of a body.
#[derive(Clone, Debug, PartialEq)]
pub struct StateDef {
    /// The collider set the body has in this state.
    pub colliders: ColliderSetId,
    /// The mass properties in this state.
    pub mass: MassProps,
    /// The motion type in this state.
    pub motion: MotionType,
    /// The collision filter in this state.
    pub filter: Filter,
    /// The movement model in this state.
    pub movement: MovementModelId,
    /// A game event code carried by [`super::ModeEvent::EnterState`].
    pub on_enter: u32,
    /// A game event code carried by [`super::ModeEvent::ExitState`].
    pub on_exit: u32,
}

impl StateDef {
    /// A dynamic state with `colliders` and `mass`, the default filter, movement model 0 and event
    /// codes 0.
    pub fn new(colliders: ColliderSetId, mass: MassProps) -> Self {
        Self {
            colliders,
            mass,
            motion: MotionType::Dynamic,
            filter: Filter::DEFAULT,
            movement: MovementModelId(0),
            on_enter: 0,
            on_exit: 0,
        }
    }
}

/// What starts a transition from a settled state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// The pending request ([`super::ModeMachine::request`]) names the transition's to state.
    Request,
    /// The machine has been settled in the from state at least this many ticks.
    After(u32),
    /// [`super::ModeHooks::trigger`] returns true.
    Hook(HookId),
}

/// The entry condition a triggered transition must also pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    /// No condition.
    Always,
    /// [`super::ModeHooks::condition`] returns true.
    Hook(HookId),
}

/// What a request for another state does to a running transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptRule {
    /// Settle in the from state now; the request stays pending.
    Cancel,
    /// Run the clock back to 0 and settle in the from state; the request stays pending.
    Reverse,
    /// Run to the end; the request waits.
    Finish,
    /// Drop the request.
    Ignore,
    /// [`super::ModeHooks::interrupt`] picks.
    Hook(HookId),
}

/// The interruption rules of a transition, by phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupts {
    /// The rule while elapsed `< commit_at`.
    pub early: InterruptRule,
    /// The rule from elapsed `commit_at` on.
    pub late: InterruptRule,
    /// The commit point in ticks, at most the duration.
    pub commit_at: u32,
}

impl Interrupts {
    /// The same rule in both phases.
    pub const fn always(rule: InterruptRule) -> Self {
        Self {
            early: rule,
            late: rule,
            commit_at: 0,
        }
    }
}

/// The blend weight `α` of a transition at elapsed `e` of duration `d`.
#[derive(Clone, Debug, PartialEq)]
pub enum BlendCurve {
    /// `α = 1` when `e ≥ at`, else 0.
    Step {
        /// The switch tick.
        at: u32,
    },
    /// `α = e / d`.
    Linear,
    /// `t = e / d`, `α = (t · t) · (3 − 2 · t)`.
    Smooth,
    /// `α = table[e]`; `d + 1` entries, each finite and in `[0, 1]`.
    Table(Vec<f32>),
    /// [`super::ModeHooks::alpha`].
    Hook(HookId),
}

/// How a blended scalar goes from `x` to `y` at weight `α`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LerpForm {
    /// `((1 − α) · x) + (α · y)`: exactly `x` at 0 and `y` at 1.
    Weighted,
    /// `x + (α · (y − x))`: exactly `x` at 0; monotone in `α`.
    Delta,
}

/// When a discrete selection switches from the from state's value to the to state's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchAt {
    /// At elapsed 0.
    Start,
    /// At elapsed `d` (the settle).
    End,
    /// At elapsed `k` (at most `d`).
    Tick(u32),
}

impl SwitchAt {
    pub(crate) fn tick(self, duration: u32) -> u32 {
        match self {
            Self::Start => 0,
            Self::End => duration,
            Self::Tick(k) => k,
        }
    }
}

/// How the mass properties go from state to state.
#[derive(Clone, Debug, PartialEq)]
pub enum MassBlend {
    /// One switch, no blend.
    Switch(SwitchAt),
    /// Every field blended at `α = curve(e, d)` with `form`.
    Curve {
        /// The weight curve.
        curve: BlendCurve,
        /// The lerp form.
        form: LerpForm,
    },
    /// [`super::ModeHooks::blend_mass`].
    Hook(HookId),
}

/// A collider set a transition switches to at an elapsed tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColliderStage {
    /// The elapsed tick, below the duration.
    pub at: u32,
    /// The set from that tick on.
    pub set: ColliderSetId,
}

/// What a collider swap that overlaps another shape deeper than the slop does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OverlapRule {
    /// Hold the clock and probe again next tick; refuse after `max_ticks` deferred ticks.
    Defer {
        /// Deferred ticks before a refusal.
        max_ticks: u32,
    },
    /// Do not swap.
    Refuse,
    /// Swap; the contact solve separates the bodies no faster than `push_out_speed` (m/s).
    Accept {
        /// The push-out speed cap, finite and positive.
        push_out_speed: f32,
    },
    /// [`super::ModeHooks::overlap`] decides.
    Hook(HookId),
}

/// What a refused swap mid-transition does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusedMidRule {
    /// Settle in the from state now.
    Cancel,
    /// Run the clock back from the current elapsed tick.
    Reverse,
}

/// One timed transition.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionDef {
    /// The from state; `None` is any state other than `to`.
    pub from: Option<StateId>,
    /// The to state.
    pub to: StateId,
    /// Duration in ticks, at most 2^24 − 1. 0 settles on the tick it starts.
    pub duration: u32,
    /// What starts it.
    pub trigger: Trigger,
    /// The entry condition.
    pub condition: Condition,
    /// The interruption rules.
    pub interrupts: Interrupts,
    /// Collider stages, ascending and below the duration. Empty: one switch at the end.
    pub collider_stages: Vec<ColliderStage>,
    /// When the motion type switches.
    pub motion_at: SwitchAt,
    /// When the filter switches.
    pub filter_at: SwitchAt,
    /// When the movement model switches.
    pub movement_at: SwitchAt,
    /// How the mass properties go.
    pub mass: MassBlend,
    /// The overlap rule for forward swaps.
    pub overlap: OverlapRule,
    /// What a refused forward swap does once the transition has started.
    pub refused_mid: RefusedMidRule,
    /// The push-out speed cap of a swap back toward the from state (m/s), finite and positive.
    pub return_push_speed: f32,
}

impl TransitionDef {
    /// A request-triggered transition: no condition, every switch at the end, a linear weighted mass
    /// blend, `Finish` interruption, deferral up to the duration (at least one tick), cancel on a
    /// refusal mid-way, return push-out at 1 m/s.
    pub fn new(from: Option<StateId>, to: StateId, duration: u32) -> Self {
        let max_ticks = duration;
        let max_ticks = max_ticks.max(1);
        Self {
            from,
            to,
            duration,
            trigger: Trigger::Request,
            condition: Condition::Always,
            interrupts: Interrupts::always(InterruptRule::Finish),
            collider_stages: Vec::new(),
            motion_at: SwitchAt::End,
            filter_at: SwitchAt::End,
            movement_at: SwitchAt::End,
            mass: MassBlend::Curve {
                curve: BlendCurve::Linear,
                form: LerpForm::Weighted,
            },
            overlap: OverlapRule::Defer { max_ticks },
            refused_mid: RefusedMidRule::Cancel,
            return_push_speed: 1.0,
        }
    }
}

/// When the machine acts relative to the physics step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize)]
pub enum ApplyPoint {
    /// In [`super::ModeMachine::pre_step`]: the step solves the new shapes and mass.
    #[default]
    BeforeStep,
    /// In [`super::ModeMachine::post_step`]: the step solves the old ones; the change shows next step.
    AfterStep,
}

/// What happens to a pending request no candidate transition took on a settled tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UnmatchedRequest {
    /// Drop it (event `RequestDropped`).
    #[default]
    Drop,
    /// Keep it pending.
    Keep,
}

/// A whole machine definition.
#[derive(Clone, Debug, PartialEq)]
pub struct MachineDef {
    /// The states; [`StateId`] indexes this. At most 65 535.
    pub states: Vec<StateDef>,
    /// The transitions; the index is the transition's id. At most 65 535.
    pub transitions: Vec<TransitionDef>,
    /// The state a new machine starts settled in.
    pub initial: StateId,
    /// When the machine acts.
    pub apply_point: ApplyPoint,
    /// The overlap depth below which a swap needs no rule, finite and non-negative. Default
    /// [`LINEAR_SLOP`].
    pub slop: f32,
    /// What an unmatched request does.
    pub unmatched: UnmatchedRequest,
}

impl MachineDef {
    /// `states` and no transitions, starting in `initial`, acting before the step, slop
    /// [`LINEAR_SLOP`], unmatched requests dropped.
    pub fn new(states: Vec<StateDef>, initial: StateId) -> Self {
        Self {
            states,
            transitions: Vec::new(),
            initial,
            apply_point: ApplyPoint::BeforeStep,
            slop: LINEAR_SLOP,
            unmatched: UnmatchedRequest::Drop,
        }
    }

    /// Check the def and build its candidate order.
    pub fn compile(self) -> Result<ModeProgram, ModeDefError> {
        self.validate()?;
        let n = self.states.len();
        let mut by_state: Vec<Vec<u16>> = vec![Vec::new(); n];
        let mut any = Vec::new();
        for (i, t) in self.transitions.iter().enumerate() {
            let i = i as u16;
            match t.from {
                Some(s) => by_state[usize::from(s.0)].push(i),
                None => any.push(i),
            }
        }
        let fingerprint = self.state_hash();
        Ok(ModeProgram {
            def: self,
            by_state,
            any,
            fingerprint,
        })
    }

    /// Every rule [`MachineDef::compile`] checks, first failure first.
    pub fn validate(&self) -> Result<(), ModeDefError> {
        if self.states.is_empty() {
            return Err(ModeDefError::NoStates);
        }
        if self.states.len() > usize::from(u16::MAX) {
            return Err(ModeDefError::TooManyStates);
        }
        if self.transitions.len() > usize::from(u16::MAX) {
            return Err(ModeDefError::TooManyTransitions);
        }
        let n = self.states.len();
        if usize::from(self.initial.0) >= n {
            return Err(ModeDefError::BadInitial);
        }
        if !(self.slop.is_finite() && self.slop >= 0.0) {
            return Err(ModeDefError::BadSlop);
        }
        for (i, s) in self.states.iter().enumerate() {
            if !s.mass.is_valid() {
                return Err(ModeDefError::BadMass { state: i as u16 });
            }
        }
        for (i, t) in self.transitions.iter().enumerate() {
            validate_transition(t, n).map_err(|kind| ModeDefError::Transition {
                transition: i as u16,
                kind,
            })?;
        }
        Ok(())
    }
}

/// The longest duration: elapsed ticks stay exact as `f32`.
pub const MAX_DURATION: u32 = (1 << 24) - 1;

fn validate_transition(t: &TransitionDef, n: usize) -> Result<(), TransitionError> {
    if usize::from(t.to.0) >= n {
        return Err(TransitionError::BadState);
    }
    if let Some(f) = t.from {
        if usize::from(f.0) >= n {
            return Err(TransitionError::BadState);
        }
        if f == t.to {
            return Err(TransitionError::SelfTransition);
        }
    }
    let d = t.duration;
    if d > MAX_DURATION {
        return Err(TransitionError::DurationTooLong);
    }
    if t.interrupts.commit_at > d {
        return Err(TransitionError::CommitOutOfRange);
    }
    let mut last: Option<u32> = None;
    for s in &t.collider_stages {
        if s.at >= d {
            return Err(TransitionError::StageOutOfRange);
        }
        if last.is_some_and(|l| s.at <= l) {
            return Err(TransitionError::StagesNotAscending);
        }
        last = Some(s.at);
    }
    for w in [t.motion_at, t.filter_at, t.movement_at] {
        if let SwitchAt::Tick(k) = w
            && k > d
        {
            return Err(TransitionError::SwitchOutOfRange);
        }
    }
    match &t.mass {
        MassBlend::Switch(SwitchAt::Tick(k)) if *k > d => return Err(TransitionError::SwitchOutOfRange),
        MassBlend::Curve { curve, .. } => validate_curve(curve, d)?,
        _ => {}
    }
    match t.overlap {
        OverlapRule::Accept { push_out_speed } if !is_speed(push_out_speed) => {
            return Err(TransitionError::BadPushSpeed);
        }
        _ => {}
    }
    if !is_speed(t.return_push_speed) {
        return Err(TransitionError::BadPushSpeed);
    }
    Ok(())
}

fn validate_curve(curve: &BlendCurve, d: u32) -> Result<(), TransitionError> {
    match curve {
        BlendCurve::Step { at } if *at > d => Err(TransitionError::SwitchOutOfRange),
        BlendCurve::Table(v) => {
            if v.len() as u64 != u64::from(d) + 1 {
                return Err(TransitionError::TableLength);
            }
            // A NaN compares false against both ends, so the range refuses it too.
            if v.iter().any(|a| !(0.0..=1.0).contains(a)) {
                return Err(TransitionError::BadAlphaTable);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_speed(v: f32) -> bool {
    v.is_finite() && v > 0.0
}

/// A checked [`MachineDef`] with its candidate order and fingerprint. Share one per body type.
#[derive(Clone, Debug)]
pub struct ModeProgram {
    def: MachineDef,
    by_state: Vec<Vec<u16>>,
    any: Vec<u16>,
    fingerprint: u64,
}

impl ModeProgram {
    /// The def.
    pub fn def(&self) -> &MachineDef {
        &self.def
    }

    /// The def's [`StateHash`], folded into every [`super::ModeState`] hash and checked on restore.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// The candidate transitions of `state` in firing order: the ones from `state` by index, then the
    /// any-state ones by index (those that go to `state` are skipped when tried).
    pub fn candidates(&self, state: StateId) -> impl Iterator<Item = u16> + '_ {
        let own = self
            .by_state
            .get(usize::from(state.0))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        own.iter().chain(self.any.iter()).copied()
    }

    pub(crate) fn state(&self, s: StateId) -> &StateDef {
        &self.def.states[usize::from(s.0)]
    }

    pub(crate) fn transition(&self, k: u16) -> &TransitionDef {
        &self.def.transitions[usize::from(k)]
    }
}

/// Why a [`MachineDef`] is refused. [`ModeDefError::code`] is the stable lowercase code agents see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeDefError {
    /// No states. Code `no_states`.
    NoStates,
    /// More than 65 535 states. Code `too_many_states`.
    TooManyStates,
    /// More than 65 535 transitions. Code `too_many_transitions`.
    TooManyTransitions,
    /// The initial state is not a state. Code `bad_initial`.
    BadInitial,
    /// The slop is negative or not finite. Code `bad_slop`.
    BadSlop,
    /// A state's mass properties are negative or not finite. Code `bad_mass`.
    BadMass {
        /// The state.
        state: u16,
    },
    /// A transition breaks a rule; the code is the [`TransitionError`]'s.
    Transition {
        /// The transition.
        transition: u16,
        /// The rule.
        kind: TransitionError,
    },
    /// A saved [`super::ModeState`] was made under another program, or names a state or transition
    /// this program lacks. Code `state_mismatch`.
    StateMismatch,
}

/// The rule a [`TransitionDef`] breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionError {
    /// `from` or `to` is not a state. Code `bad_state`.
    BadState,
    /// `from == to`. Code `self_transition`.
    SelfTransition,
    /// Duration over [`MAX_DURATION`]. Code `duration_too_long`.
    DurationTooLong,
    /// `commit_at` over the duration. Code `commit_out_of_range`.
    CommitOutOfRange,
    /// A collider stage at or past the duration. Code `stage_out_of_range`.
    StageOutOfRange,
    /// Collider stages not strictly ascending. Code `stages_not_ascending`.
    StagesNotAscending,
    /// A switch tick past the duration. Code `switch_out_of_range`.
    SwitchOutOfRange,
    /// An alpha table not `duration + 1` long. Code `table_length`.
    TableLength,
    /// An alpha table entry outside `[0, 1]`: negative, above 1, or not finite. Code
    /// `bad_alpha_table`.
    BadAlphaTable,
    /// A push-out speed not finite and positive. Code `bad_push_speed`.
    BadPushSpeed,
}

impl TransitionError {
    /// The stable lowercase code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadState => "bad_state",
            Self::SelfTransition => "self_transition",
            Self::DurationTooLong => "duration_too_long",
            Self::CommitOutOfRange => "commit_out_of_range",
            Self::StageOutOfRange => "stage_out_of_range",
            Self::StagesNotAscending => "stages_not_ascending",
            Self::SwitchOutOfRange => "switch_out_of_range",
            Self::TableLength => "table_length",
            Self::BadAlphaTable => "bad_alpha_table",
            Self::BadPushSpeed => "bad_push_speed",
        }
    }
}

impl ModeDefError {
    /// The stable lowercase code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoStates => "no_states",
            Self::TooManyStates => "too_many_states",
            Self::TooManyTransitions => "too_many_transitions",
            Self::BadInitial => "bad_initial",
            Self::BadSlop => "bad_slop",
            Self::BadMass { .. } => "bad_mass",
            Self::Transition { kind, .. } => kind.code(),
            Self::StateMismatch => "state_mismatch",
        }
    }
}

impl fmt::Display for ModeDefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMass { state } => write!(f, "{}: state {state}", self.code()),
            Self::Transition { transition, .. } => write!(f, "{}: transition {transition}", self.code()),
            _ => f.write_str(self.code()),
        }
    }
}

impl std::error::Error for ModeDefError {}

// The def's fingerprint: every field, declaration order, enum variants as their index.

impl StateHash for StateId {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
    }
}

impl StateHash for HookId {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
    }
}

impl StateHash for ColliderSetId {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
    }
}

impl StateHash for MovementModelId {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
    }
}

impl StateHash for MotionType {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(*self as u64);
    }
}

impl StateHash for Filter {
    fn hash_into(&self, mix: &mut Mix) {
        self.category.hash_into(mix);
        self.mask.hash_into(mix);
    }
}

impl StateHash for StateDef {
    fn hash_into(&self, mix: &mut Mix) {
        self.colliders.hash_into(mix);
        self.mass.hash_into(mix);
        self.motion.hash_into(mix);
        self.filter.hash_into(mix);
        self.movement.hash_into(mix);
        self.on_enter.hash_into(mix);
        self.on_exit.hash_into(mix);
    }
}

impl StateHash for Trigger {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Request => mix.u64(0),
            Self::After(n) => (1u8, *n).hash_into(mix),
            Self::Hook(h) => (2u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for Condition {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Always => mix.u64(0),
            Self::Hook(h) => (1u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for InterruptRule {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Cancel => mix.u64(0),
            Self::Reverse => mix.u64(1),
            Self::Finish => mix.u64(2),
            Self::Ignore => mix.u64(3),
            Self::Hook(h) => (4u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for Interrupts {
    fn hash_into(&self, mix: &mut Mix) {
        self.early.hash_into(mix);
        self.late.hash_into(mix);
        self.commit_at.hash_into(mix);
    }
}

impl StateHash for BlendCurve {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Step { at } => (0u8, *at).hash_into(mix),
            Self::Linear => mix.u64(1),
            Self::Smooth => mix.u64(2),
            Self::Table(v) => (3u8, v).hash_into(mix),
            Self::Hook(h) => (4u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for SwitchAt {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Start => mix.u64(0),
            Self::End => mix.u64(1),
            Self::Tick(k) => (2u8, *k).hash_into(mix),
        }
    }
}

impl StateHash for MassBlend {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Switch(w) => (0u8, *w).hash_into(mix),
            Self::Curve { curve, form } => {
                mix.u64(1);
                curve.hash_into(mix);
                mix.u64(*form as u64);
            }
            Self::Hook(h) => (2u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for ColliderStage {
    fn hash_into(&self, mix: &mut Mix) {
        self.at.hash_into(mix);
        self.set.hash_into(mix);
    }
}

impl StateHash for OverlapRule {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Defer { max_ticks } => (0u8, *max_ticks).hash_into(mix),
            Self::Refuse => mix.u64(1),
            Self::Accept { push_out_speed } => (2u8, *push_out_speed).hash_into(mix),
            Self::Hook(h) => (3u8, *h).hash_into(mix),
        }
    }
}

impl StateHash for TransitionDef {
    fn hash_into(&self, mix: &mut Mix) {
        self.from.hash_into(mix);
        self.to.hash_into(mix);
        self.duration.hash_into(mix);
        self.trigger.hash_into(mix);
        self.condition.hash_into(mix);
        self.interrupts.hash_into(mix);
        self.collider_stages.hash_into(mix);
        self.motion_at.hash_into(mix);
        self.filter_at.hash_into(mix);
        self.movement_at.hash_into(mix);
        self.mass.hash_into(mix);
        self.overlap.hash_into(mix);
        mix.u64(self.refused_mid as u64);
        self.return_push_speed.hash_into(mix);
    }
}

impl StateHash for MachineDef {
    fn hash_into(&self, mix: &mut Mix) {
        self.states.hash_into(mix);
        self.transitions.hash_into(mix);
        self.initial.hash_into(mix);
        mix.u64(self.apply_point as u64);
        self.slop.hash_into(mix);
        mix.u64(self.unmatched as u64);
    }
}
