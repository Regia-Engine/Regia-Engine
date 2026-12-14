// SPDX-License-Identifier: MPL-2.0
//! The running machine: [`ModeMachine`], its saved [`ModeState`], and the [`ModeBody`] and
//! [`ModeHooks`] seams.

use std::sync::Arc;

use super::def::{
    ApplyPoint, BlendCurve, ColliderSetId, Condition, Filter, HookId, InterruptRule, LerpForm, MassBlend,
    MassProps, ModeDefError, ModeProgram, MotionType, MovementModelId, OverlapRule, RefusedMidRule, StateId,
    TransitionDef, Trigger, UnmatchedRequest,
};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// How the world separates a body whose new collider set overlaps another shape.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub enum Separation {
    /// The overlap is within the slop: nothing to separate.
    None,
    /// The contact solve separates the shapes no faster than `max_speed` (m/s), the same cap as the
    /// world's contact push-out speed. The world never moves the body by a position write for it.
    PushOut {
        /// The push-out speed cap.
        max_speed: f32,
    },
}

/// The world side of a machine: one body's shapes, mass and movement.
///
/// Implementations add and remove shapes through the world's own shape calls, so broadphase,
/// contact and sleep state see an ordinary shape change. The machine never asks for a position write.
pub trait ModeBody {
    /// The deepest overlap (m) `set` would have with any other body's shape if it replaced the
    /// body's current set now; 0 when it touches nothing. A NaN is treated as deeper than the slop.
    fn overlap_depth(&self, set: ColliderSetId) -> f32;
    /// Replace the body's collider set.
    fn set_colliders(&mut self, set: ColliderSetId, separation: Separation);
    /// Set the mass properties.
    fn set_mass(&mut self, mass: &MassProps);
    /// Set the motion type.
    fn set_motion(&mut self, motion: MotionType);
    /// Set the collision filter on every shape of the body.
    fn set_filter(&mut self, filter: Filter);
    /// Select the movement model.
    fn set_movement(&mut self, model: MovementModelId);
}

/// What a hook sees: the machine tick and where the machine is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookContext {
    /// The machine tick of this call.
    pub tick: u64,
    /// The settled state, or the from state of the running transition.
    pub state: StateId,
    /// Ticks settled in `state` (0 while in transition).
    pub in_state: u32,
    /// The candidate (settled) or running transition.
    pub transition: Option<u16>,
    /// Elapsed ticks of the running transition (0 when settled).
    pub elapsed: u32,
    /// The pending request.
    pub request: Option<StateId>,
}

/// What a hook-chosen interruption does; the non-hook [`InterruptRule`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum InterruptAction {
    /// See [`InterruptRule::Cancel`].
    Cancel,
    /// See [`InterruptRule::Reverse`].
    Reverse,
    /// See [`InterruptRule::Finish`].
    Finish,
    /// See [`InterruptRule::Ignore`].
    Ignore,
}

/// What a hook-chosen overlap rule does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OverlapDecision {
    /// Hold the clock; probe again next tick (no limit but the hook's).
    Defer,
    /// Do not swap.
    Refuse,
    /// Swap with this push-out speed cap (finite and positive, else refused).
    Accept {
        /// The push-out speed cap (m/s).
        push_out_speed: f32,
    },
}

/// The swap a [`ModeHooks::overlap`] hook decides on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlapQuery {
    /// The incoming set.
    pub set: ColliderSetId,
    /// Its overlap depth.
    pub depth: f32,
    /// The def's slop.
    pub slop: f32,
    /// Ticks this swap has already been deferred.
    pub deferred: u32,
}

/// The escape hatch: what [`ModeHooks::override_step`] makes of a tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StepOverride {
    /// The normal tick.
    Run,
    /// Nothing happens this tick but the tick count.
    Skip,
    /// Settle in `state` now, whatever the machine was doing; a swap overlapping deeper than the slop
    /// gets [`Separation::PushOut`] at `push_out_speed`. An unknown state, or a speed not finite and
    /// positive, makes it [`StepOverride::Skip`].
    ForceSettle {
        /// The state.
        state: StateId,
        /// The push-out speed cap (m/s).
        push_out_speed: f32,
    },
}

/// Game code for the rule choices a def leaves to hooks. Every method must be a pure function of its
/// arguments and of state the game saves with the machine, so a restored run calls back the same
/// answers. The defaults are what a def with no hooks gets.
pub trait ModeHooks {
    /// The escape hatch, asked first on every acting tick. Default [`StepOverride::Run`].
    fn override_step(&self, ctx: &HookContext) -> StepOverride {
        let _ = ctx;
        StepOverride::Run
    }
    /// [`Trigger::Hook`]. Default false.
    fn trigger(&self, hook: HookId, ctx: &HookContext) -> bool {
        let _ = (hook, ctx);
        false
    }
    /// [`Condition::Hook`]. Default true.
    fn condition(&self, hook: HookId, ctx: &HookContext) -> bool {
        let _ = (hook, ctx);
        true
    }
    /// [`InterruptRule::Hook`] for a request for `request`. Default [`InterruptAction::Finish`].
    fn interrupt(&self, hook: HookId, ctx: &HookContext, request: StateId) -> InterruptAction {
        let _ = (hook, ctx, request);
        InterruptAction::Finish
    }
    /// [`BlendCurve::Hook`]: `α` of `transition` at `elapsed` of `duration`. Default `elapsed / duration`.
    ///
    /// Return a weight in `[0, 1]`. The machine hands the result to the lerp, and so to
    /// [`ModeBody::set_mass`], unchecked: only a def's table is checked
    /// ([`super::MachineDef::validate`]). With the `Weighted` form a weight that is not finite makes
    /// a mass that is not finite, and a weight outside `[0, 1]` a mass outside the two states' range.
    fn alpha(&self, hook: HookId, transition: u16, elapsed: u32, duration: u32) -> f32 {
        let _ = (hook, transition);
        linear_alpha(elapsed, duration)
    }
    /// [`MassBlend::Hook`]: the mass properties of `transition` at `elapsed` of `duration`. Default
    /// `from` until the end.
    ///
    /// Return a mass a settled state could have carried: finite, and at least 0. The machine hands
    /// the result to [`ModeBody::set_mass`] unchecked; [`super::MachineDef::validate`] checks a
    /// state's mass, nothing checks this one.
    fn blend_mass(
        &self,
        hook: HookId,
        transition: u16,
        elapsed: u32,
        duration: u32,
        from: &MassProps,
        to: &MassProps,
    ) -> MassProps {
        let _ = (hook, transition, elapsed, duration, to);
        *from
    }
    /// [`OverlapRule::Hook`]. Default [`OverlapDecision::Refuse`].
    fn overlap(&self, hook: HookId, ctx: &HookContext, query: &OverlapQuery) -> OverlapDecision {
        let _ = (hook, ctx, query);
        OverlapDecision::Refuse
    }
}

/// The hooks of a def that uses none.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHooks;

impl ModeHooks for NoHooks {}

/// Which way a transition's clock runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Direction {
    /// Toward the to state.
    Forward,
    /// Back toward the from state.
    Reverse,
}

/// What a machine did, in emission order. Not saved: a host drains the list every tick.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub enum ModeEvent {
    /// Left a settled state.
    ExitState {
        /// The state.
        state: StateId,
        /// Its [`super::StateDef::on_exit`].
        code: u32,
    },
    /// Settled in a state.
    EnterState {
        /// The state.
        state: StateId,
        /// Its [`super::StateDef::on_enter`].
        code: u32,
    },
    /// A transition started.
    TransitionStarted {
        /// The transition.
        transition: u16,
        /// Its from state (the current one for an any-state transition).
        from: StateId,
        /// Its to state.
        to: StateId,
    },
    /// The forward clock reached a collider stage.
    StageReached {
        /// The transition.
        transition: u16,
        /// The stage's index.
        stage: u16,
        /// The stage's set.
        set: ColliderSetId,
    },
    /// A request met a running transition's interruption rule.
    Interrupted {
        /// The transition.
        transition: u16,
        /// The requested state.
        request: StateId,
        /// What the rule did.
        action: InterruptAction,
    },
    /// A request for the to state turned a reversing transition forward again.
    Resumed {
        /// The transition.
        transition: u16,
    },
    /// A collider swap was deferred; the clock held.
    Deferred {
        /// The transition.
        transition: u16,
        /// The overlap depth.
        depth: f32,
        /// Deferred ticks so far, this one included.
        ticks: u32,
    },
    /// A collider swap was refused.
    Refused {
        /// The transition.
        transition: u16,
        /// The overlap depth.
        depth: f32,
    },
    /// A pending request was dropped.
    RequestDropped {
        /// The requested state.
        request: StateId,
    },
    /// A transition reached its to state.
    TransitionFinished {
        /// The transition.
        transition: u16,
        /// The to state.
        state: StateId,
    },
    /// A transition settled back in its from state (cancel, the end of a reverse, a refusal).
    Cancelled {
        /// The transition.
        transition: u16,
        /// The from state.
        state: StateId,
    },
    /// [`StepOverride::ForceSettle`] settled the machine.
    ForcedSettle {
        /// The state.
        state: StateId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Settled {
        state: StateId,
        in_state: u32,
    },
    Moving {
        transition: u16,
        from: StateId,
        elapsed: u32,
        direction: Direction,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    to: StateId,
    held: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Deferral {
    transition: u16,
    ticks: u32,
}

/// The discrete selections, as last handed to the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    colliders: ColliderSetId,
    motion: MotionType,
    filter: Filter,
    movement: MovementModelId,
}

/// Everything a machine keeps between ticks: save it with [`crate::Snapshot`], compare it with
/// [`StateHash`]. Restore with [`ModeMachine::from_state`] under the same [`ModeProgram`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeState {
    fingerprint: u64,
    tick: u64,
    phase: Phase,
    pending: Option<Pending>,
    deferral: Option<Deferral>,
    applied: Selection,
}

impl ModeState {
    /// The machine tick.
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// The fingerprint of the program it was saved under.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// A report for agents and logs: where one machine is.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct ModeReport {
    /// The machine tick.
    pub tick: u64,
    /// The settled state, or the from state of the running transition.
    pub state: u16,
    /// Settled or moving.
    pub phase: PhaseReport,
    /// The pending request.
    pub pending: Option<u16>,
    /// Whether the pending request is held by a `Finish` interruption.
    pub pending_held: bool,
    /// Ticks the current collider swap has been deferred.
    pub deferred_ticks: u32,
    /// The collider set last handed to the body.
    pub colliders: u32,
    /// The motion type last handed to the body.
    pub motion: MotionType,
    /// The filter last handed to the body.
    pub filter: Filter,
    /// The movement model last handed to the body.
    pub movement: u32,
    /// The program's fingerprint.
    pub fingerprint: u64,
    /// The [`ModeState`]'s [`StateHash`].
    pub state_hash: u64,
}

/// A machine's phase in a [`ModeReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum PhaseReport {
    /// Settled.
    Settled {
        /// Ticks since entering.
        ticks_in_state: u32,
    },
    /// In transition.
    Moving {
        /// The transition.
        transition: u16,
        /// Its to state.
        to: u16,
        /// Elapsed ticks.
        elapsed: u32,
        /// Its duration.
        duration: u32,
        /// Which way the clock runs.
        direction: Direction,
    },
}

/// One body's timed mode machine. See the [module docs](super) for the exact tick.
#[derive(Clone, Debug)]
pub struct ModeMachine {
    program: Arc<ModeProgram>,
    s: ModeState,
}

enum Probe {
    Go(Separation),
    Defer { depth: f32, ticks: u32 },
    Refuse { depth: f32 },
}

impl ModeMachine {
    /// A machine settled in the program's initial state at tick 0, its selections the initial
    /// state's. The world creates the body with those (or calls [`ModeMachine::sync_body`]).
    pub fn new(program: Arc<ModeProgram>) -> Self {
        let initial = program.def().initial;
        let s = ModeState {
            fingerprint: program.fingerprint(),
            tick: 0,
            phase: Phase::Settled {
                state: initial,
                in_state: 0,
            },
            pending: None,
            deferral: None,
            applied: selection_of(&program, initial),
        };
        Self { program, s }
    }

    /// A machine from a saved state; `state_mismatch` when it was saved under another program or
    /// names a state or transition out of range.
    pub fn from_state(program: Arc<ModeProgram>, state: ModeState) -> Result<Self, ModeDefError> {
        if state.fingerprint != program.fingerprint() {
            return Err(ModeDefError::StateMismatch);
        }
        let def = program.def();
        let states = def.states.len();
        let ok_state = |s: StateId| usize::from(s.0) < states;
        let ok = match state.phase {
            Phase::Settled { state: s, .. } => ok_state(s),
            Phase::Moving {
                transition,
                from,
                elapsed,
                ..
            } => def.transitions.get(usize::from(transition)).is_some_and(|t| {
                ok_state(from) && elapsed < t.duration && t.from.is_none_or(|f| f == from) && t.to != from
            }),
        } && state.pending.is_none_or(|p| ok_state(p.to))
            && state
                .deferral
                .is_none_or(|d| usize::from(d.transition) < def.transitions.len());
        if !ok {
            return Err(ModeDefError::StateMismatch);
        }
        Ok(Self { program, s: state })
    }

    /// The program.
    pub fn program(&self) -> &Arc<ModeProgram> {
        &self.program
    }

    /// The saved state.
    pub fn state(&self) -> &ModeState {
        &self.s
    }

    /// Ask for `to`; the latest request replaces an earlier one. False (and nothing recorded) when
    /// `to` is not a state.
    pub fn request(&mut self, to: StateId) -> bool {
        if usize::from(to.0) >= self.program.def().states.len() {
            return false;
        }
        self.s.pending = Some(Pending { to, held: false });
        true
    }

    /// Drop the pending request, without an event.
    pub fn clear_request(&mut self) {
        self.s.pending = None;
    }

    /// The tick before the physics step; acts when the def's apply point is
    /// [`ApplyPoint::BeforeStep`].
    pub fn pre_step(
        &mut self,
        body: &mut impl ModeBody,
        hooks: &impl ModeHooks,
        events: &mut Vec<ModeEvent>,
    ) {
        if self.program.def().apply_point == ApplyPoint::BeforeStep {
            self.act(body, hooks, events);
        }
    }

    /// The tick after the physics step; acts when the def's apply point is [`ApplyPoint::AfterStep`].
    pub fn post_step(
        &mut self,
        body: &mut impl ModeBody,
        hooks: &impl ModeHooks,
        events: &mut Vec<ModeEvent>,
    ) {
        if self.program.def().apply_point == ApplyPoint::AfterStep {
            self.act(body, hooks, events);
        }
    }

    /// Hand the body every selection and the mass of where the machine is now, without a probe (a
    /// fresh body, or one restored without its shapes).
    pub fn sync_body(&self, body: &mut impl ModeBody, hooks: &impl ModeHooks) {
        let a = self.s.applied;
        body.set_colliders(a.colliders, Separation::None);
        body.set_motion(a.motion);
        body.set_filter(a.filter);
        body.set_movement(a.movement);
        let mass = match self.s.phase {
            Phase::Settled { state, .. } => self.program.state(state).mass,
            Phase::Moving {
                transition,
                from,
                elapsed,
                ..
            } => mass_at(&self.program, hooks, transition, from, elapsed),
        };
        body.set_mass(&mass);
    }

    /// Where the machine is, for agents.
    pub fn report(&self) -> ModeReport {
        let a = self.s.applied;
        let (state, phase) = match self.s.phase {
            Phase::Settled { state, in_state } => (
                state,
                PhaseReport::Settled {
                    ticks_in_state: in_state,
                },
            ),
            Phase::Moving {
                transition,
                from,
                elapsed,
                direction,
            } => {
                let t = self.program.transition(transition);
                (
                    from,
                    PhaseReport::Moving {
                        transition,
                        to: t.to.0,
                        elapsed,
                        duration: t.duration,
                        direction,
                    },
                )
            }
        };
        ModeReport {
            tick: self.s.tick,
            state: state.0,
            phase,
            pending: self.s.pending.map(|p| p.to.0),
            pending_held: self.s.pending.is_some_and(|p| p.held),
            deferred_ticks: self.s.deferral.map_or(0, |d| d.ticks),
            colliders: a.colliders.0,
            motion: a.motion,
            filter: a.filter,
            movement: a.movement.0,
            fingerprint: self.s.fingerprint,
            state_hash: self.s.state_hash(),
        }
    }

    fn context(&self, transition: Option<u16>) -> HookContext {
        let (state, in_state, running, elapsed) = match self.s.phase {
            Phase::Settled { state, in_state } => (state, in_state, None, 0),
            Phase::Moving {
                transition,
                from,
                elapsed,
                ..
            } => (from, 0, Some(transition), elapsed),
        };
        HookContext {
            tick: self.s.tick,
            state,
            in_state,
            transition: transition.or(running),
            elapsed,
            request: self.s.pending.map(|p| p.to),
        }
    }

    fn act(&mut self, body: &mut impl ModeBody, hooks: &impl ModeHooks, events: &mut Vec<ModeEvent>) {
        let program = Arc::clone(&self.program);
        let mut cx = Cx {
            p: &program,
            body,
            hooks,
            events,
        };
        self.s.tick += 1;
        match hooks.override_step(&self.context(None)) {
            StepOverride::Run => {}
            StepOverride::Skip => return,
            StepOverride::ForceSettle {
                state,
                push_out_speed,
            } => {
                if usize::from(state.0) < program.def().states.len() && is_speed(push_out_speed) {
                    if let Phase::Settled { state: s, .. } = self.s.phase {
                        let code = program.state(s).on_exit;
                        cx.events.push(ModeEvent::ExitState { state: s, code });
                    }
                    cx.events.push(ModeEvent::ForcedSettle { state });
                    self.settle(&mut cx, state, push_out_speed);
                    let code = program.state(state).on_enter;
                    cx.events.push(ModeEvent::EnterState { state, code });
                }
                return;
            }
        }
        match self.s.phase {
            Phase::Settled { state, in_state } => self.settled_tick(&mut cx, state, in_state),
            Phase::Moving {
                transition,
                from,
                elapsed,
                direction,
            } => self.moving_tick(&mut cx, transition, from, elapsed, direction),
        }
    }

    fn settled_tick<B: ModeBody, H: ModeHooks>(&mut self, cx: &mut Cx<'_, B, H>, s: StateId, in_state: u32) {
        let p = cx.p;
        let n = in_state.saturating_add(1);
        self.s.phase = Phase::Settled {
            state: s,
            in_state: n,
        };
        let prev = self.s.deferral.take();
        let pending = self.s.pending.map(|q| q.to);
        for k in p.candidates(s) {
            let t = p.transition(k);
            if t.to == s {
                continue;
            }
            let ctx = self.context(Some(k));
            let triggered = match t.trigger {
                Trigger::Request => pending == Some(t.to),
                Trigger::After(m) => n >= m,
                Trigger::Hook(h) => cx.hooks.trigger(h, &ctx),
            };
            if !triggered {
                continue;
            }
            if let Condition::Hook(h) = t.condition
                && !cx.hooks.condition(h, &ctx)
            {
                continue;
            }
            let set = colliders_at(p, t, s, 0);
            let deferred = prev.filter(|d| d.transition == k).map_or(0, |d| d.ticks);
            match self.probe(cx, t, &ctx, set, deferred) {
                Probe::Go(sep) => {
                    self.start(cx, k, s, sep);
                    return;
                }
                Probe::Defer { depth, ticks } => {
                    self.s.deferral = Some(Deferral { transition: k, ticks });
                    cx.events.push(ModeEvent::Deferred {
                        transition: k,
                        depth,
                        ticks,
                    });
                    return;
                }
                Probe::Refuse { depth } => {
                    cx.events.push(ModeEvent::Refused { transition: k, depth });
                }
            }
        }
        if let Some(q) = self.s.pending
            && p.def().unmatched == UnmatchedRequest::Drop
        {
            self.s.pending = None;
            cx.events.push(ModeEvent::RequestDropped { request: q.to });
        }
    }

    fn start<B: ModeBody, H: ModeHooks>(
        &mut self,
        cx: &mut Cx<'_, B, H>,
        k: u16,
        s: StateId,
        sep: Separation,
    ) {
        let p = cx.p;
        let t = p.transition(k);
        cx.events.push(ModeEvent::ExitState {
            state: s,
            code: p.state(s).on_exit,
        });
        cx.events.push(ModeEvent::TransitionStarted {
            transition: k,
            from: s,
            to: t.to,
        });
        if self.s.pending.is_some_and(|q| q.to == t.to) {
            self.s.pending = None;
        }
        if t.duration == 0 {
            self.swap(cx, colliders_at(p, t, s, 0), sep);
            self.finish_forward(cx, k);
            return;
        }
        self.s.phase = Phase::Moving {
            transition: k,
            from: s,
            elapsed: 0,
            direction: Direction::Forward,
        };
        self.advance_to(cx, k, (s, 0), sep);
    }

    fn moving_tick<B: ModeBody, H: ModeHooks>(
        &mut self,
        cx: &mut Cx<'_, B, H>,
        k: u16,
        from: StateId,
        e: u32,
        mut dir: Direction,
    ) {
        let p = cx.p;
        let t = p.transition(k);
        if let Some(q) = self.s.pending
            && !q.held
        {
            match dir {
                Direction::Forward if q.to == t.to => self.s.pending = None,
                Direction::Forward => {
                    let rule = if e < t.interrupts.commit_at {
                        t.interrupts.early
                    } else {
                        t.interrupts.late
                    };
                    let action = match rule {
                        InterruptRule::Cancel => InterruptAction::Cancel,
                        InterruptRule::Reverse => InterruptAction::Reverse,
                        InterruptRule::Finish => InterruptAction::Finish,
                        InterruptRule::Ignore => InterruptAction::Ignore,
                        InterruptRule::Hook(h) => cx.hooks.interrupt(h, &self.context(None), q.to),
                    };
                    cx.events.push(ModeEvent::Interrupted {
                        transition: k,
                        request: q.to,
                        action,
                    });
                    match action {
                        InterruptAction::Cancel => {
                            self.finish_back(cx, k, from, t.return_push_speed);
                            return;
                        }
                        InterruptAction::Reverse => dir = Direction::Reverse,
                        InterruptAction::Finish => self.s.pending = Some(Pending { to: q.to, held: true }),
                        InterruptAction::Ignore => {
                            self.s.pending = None;
                            cx.events.push(ModeEvent::RequestDropped { request: q.to });
                        }
                    }
                }
                Direction::Reverse if q.to == t.to => {
                    self.s.pending = None;
                    dir = Direction::Forward;
                    cx.events.push(ModeEvent::Resumed { transition: k });
                }
                Direction::Reverse if q.to == from => self.s.pending = None,
                Direction::Reverse => {}
            }
        }
        self.s.phase = Phase::Moving {
            transition: k,
            from,
            elapsed: e,
            direction: dir,
        };
        match dir {
            Direction::Reverse => {
                self.s.deferral = None;
                if e <= 1 {
                    self.finish_back(cx, k, from, t.return_push_speed);
                } else {
                    let e2 = e - 1;
                    let set = colliders_at(p, t, from, e2);
                    let sep = return_separation(p, &*cx.body, set, t.return_push_speed);
                    self.advance_to(cx, k, (from, e2), sep);
                }
            }
            Direction::Forward => {
                let e2 = e + 1;
                let set = colliders_at(p, t, from, e2);
                let prev = self.s.deferral.take();
                let deferred = prev.filter(|d| d.transition == k).map_or(0, |d| d.ticks);
                let ctx = self.context(None);
                match self.probe(cx, t, &ctx, set, deferred) {
                    Probe::Go(sep) if e2 == t.duration => {
                        self.swap(cx, set, sep);
                        self.finish_forward(cx, k);
                    }
                    Probe::Go(sep) => self.advance_to(cx, k, (from, e2), sep),
                    Probe::Defer { depth, ticks } => {
                        self.s.deferral = Some(Deferral { transition: k, ticks });
                        cx.events.push(ModeEvent::Deferred {
                            transition: k,
                            depth,
                            ticks,
                        });
                    }
                    Probe::Refuse { depth } => {
                        cx.events.push(ModeEvent::Refused { transition: k, depth });
                        match t.refused_mid {
                            RefusedMidRule::Cancel => self.finish_back(cx, k, from, t.return_push_speed),
                            RefusedMidRule::Reverse => {
                                self.s.phase = Phase::Moving {
                                    transition: k,
                                    from,
                                    elapsed: e,
                                    direction: Direction::Reverse,
                                };
                            }
                        }
                    }
                }
            }
        }
    }

    /// Move the clock to elapsed `at.1` (below the duration) of transition `k` from state `at.0`:
    /// collider swap with `sep`, the other selections, the mass, and a stage event when the forward
    /// clock lands on a stage.
    fn advance_to<B: ModeBody, H: ModeHooks>(
        &mut self,
        cx: &mut Cx<'_, B, H>,
        k: u16,
        at: (StateId, u32),
        sep: Separation,
    ) {
        let (from, e) = at;
        let p = cx.p;
        let t = p.transition(k);
        let Phase::Moving { direction, .. } = self.s.phase else {
            return;
        };
        self.s.phase = Phase::Moving {
            transition: k,
            from,
            elapsed: e,
            direction,
        };
        let sel = selection_at(p, t, from, e);
        self.swap(cx, sel.colliders, sep);
        self.apply_rest(cx, sel);
        let mass = mass_at(p, cx.hooks, k, from, e);
        cx.body.set_mass(&mass);
        if direction == Direction::Forward
            && let Some(i) = t.collider_stages.iter().position(|st| st.at == e)
        {
            cx.events.push(ModeEvent::StageReached {
                transition: k,
                stage: i as u16,
                set: t.collider_stages[i].set,
            });
        }
    }

    fn finish_forward<B: ModeBody, H: ModeHooks>(&mut self, cx: &mut Cx<'_, B, H>, k: u16) {
        let p = cx.p;
        let to = p.transition(k).to;
        self.apply_rest(cx, selection_of(p, to));
        cx.body.set_mass(&p.state(to).mass);
        self.enter(to);
        cx.events.push(ModeEvent::TransitionFinished {
            transition: k,
            state: to,
        });
        cx.events.push(ModeEvent::EnterState {
            state: to,
            code: p.state(to).on_enter,
        });
    }

    fn finish_back<B: ModeBody, H: ModeHooks>(
        &mut self,
        cx: &mut Cx<'_, B, H>,
        k: u16,
        from: StateId,
        push_out_speed: f32,
    ) {
        self.settle(cx, from, push_out_speed);
        cx.events.push(ModeEvent::Cancelled {
            transition: k,
            state: from,
        });
        cx.events.push(ModeEvent::EnterState {
            state: from,
            code: cx.p.state(from).on_enter,
        });
    }

    /// Every selection and the mass to `x`'s own, the collider swap always taken (push-out above the
    /// slop), then settled in `x`.
    fn settle<B: ModeBody, H: ModeHooks>(&mut self, cx: &mut Cx<'_, B, H>, x: StateId, push_out_speed: f32) {
        let p = cx.p;
        let sel = selection_of(p, x);
        let sep = return_separation(p, &*cx.body, sel.colliders, push_out_speed);
        self.swap(cx, sel.colliders, sep);
        self.apply_rest(cx, sel);
        cx.body.set_mass(&p.state(x).mass);
        self.enter(x);
    }

    fn enter(&mut self, x: StateId) {
        self.s.phase = Phase::Settled {
            state: x,
            in_state: 0,
        };
        self.s.deferral = None;
        if let Some(q) = self.s.pending.as_mut() {
            q.held = false;
        }
    }

    fn swap<B: ModeBody, H: ModeHooks>(
        &mut self,
        cx: &mut Cx<'_, B, H>,
        set: ColliderSetId,
        sep: Separation,
    ) {
        if self.s.applied.colliders != set {
            cx.body.set_colliders(set, sep);
            self.s.applied.colliders = set;
        }
    }

    fn apply_rest<B: ModeBody, H: ModeHooks>(&mut self, cx: &mut Cx<'_, B, H>, sel: Selection) {
        let a = &mut self.s.applied;
        if a.motion != sel.motion {
            cx.body.set_motion(sel.motion);
            a.motion = sel.motion;
        }
        if a.filter != sel.filter {
            cx.body.set_filter(sel.filter);
            a.filter = sel.filter;
        }
        if a.movement != sel.movement {
            cx.body.set_movement(sel.movement);
            a.movement = sel.movement;
        }
    }

    /// The forward overlap rule for a swap to `set` that has been deferred `deferred` ticks.
    fn probe<B: ModeBody, H: ModeHooks>(
        &self,
        cx: &Cx<'_, B, H>,
        t: &TransitionDef,
        ctx: &HookContext,
        set: ColliderSetId,
        deferred: u32,
    ) -> Probe {
        if set == self.s.applied.colliders {
            return Probe::Go(Separation::None);
        }
        let slop = cx.p.def().slop;
        let depth = cx.body.overlap_depth(set);
        if depth <= slop {
            return Probe::Go(Separation::None);
        }
        let ticks = deferred.saturating_add(1);
        match t.overlap {
            OverlapRule::Defer { max_ticks } if deferred < max_ticks => Probe::Defer { depth, ticks },
            OverlapRule::Defer { .. } | OverlapRule::Refuse => Probe::Refuse { depth },
            OverlapRule::Accept { push_out_speed } => Probe::Go(Separation::PushOut {
                max_speed: push_out_speed,
            }),
            OverlapRule::Hook(h) => {
                let q = OverlapQuery {
                    set,
                    depth,
                    slop,
                    deferred,
                };
                match cx.hooks.overlap(h, ctx, &q) {
                    OverlapDecision::Defer => Probe::Defer { depth, ticks },
                    OverlapDecision::Accept { push_out_speed } if is_speed(push_out_speed) => {
                        Probe::Go(Separation::PushOut {
                            max_speed: push_out_speed,
                        })
                    }
                    OverlapDecision::Accept { .. } | OverlapDecision::Refuse => Probe::Refuse { depth },
                }
            }
        }
    }
}

/// The machine's view of one acting call: the program, the body, the hooks and the event list.
struct Cx<'a, B: ModeBody, H: ModeHooks> {
    p: &'a ModeProgram,
    body: &'a mut B,
    hooks: &'a H,
    events: &'a mut Vec<ModeEvent>,
}

fn is_speed(v: f32) -> bool {
    v.is_finite() && v > 0.0
}

/// `α = e / d` (1 when `d = 0`).
pub(crate) fn linear_alpha(e: u32, d: u32) -> f32 {
    if d == 0 { 1.0 } else { e as f32 / d as f32 }
}

fn alpha(curve: &BlendCurve, hooks: &impl ModeHooks, k: u16, e: u32, d: u32) -> f32 {
    match curve {
        BlendCurve::Step { at } => {
            if e >= *at {
                1.0
            } else {
                0.0
            }
        }
        BlendCurve::Linear => linear_alpha(e, d),
        BlendCurve::Smooth => {
            let t = linear_alpha(e, d);
            (t * t) * (3.0 - 2.0 * t)
        }
        BlendCurve::Table(v) => v.get(e as usize).copied().unwrap_or(1.0),
        BlendCurve::Hook(h) => hooks.alpha(*h, k, e, d),
    }
}

fn lerp(x: f32, y: f32, a: f32, form: LerpForm) -> f32 {
    match form {
        LerpForm::Weighted => ((1.0 - a) * x) + (a * y),
        LerpForm::Delta => x + (a * (y - x)),
    }
}

fn lerp3(x: crate::linalg::Vec3, y: crate::linalg::Vec3, a: f32, form: LerpForm) -> crate::linalg::Vec3 {
    crate::linalg::Vec3::new(
        lerp(x.x, y.x, a, form),
        lerp(x.y, y.y, a, form),
        lerp(x.z, y.z, a, form),
    )
}

fn lerp_mass(x: &MassProps, y: &MassProps, a: f32, form: LerpForm) -> MassProps {
    MassProps {
        mass: lerp(x.mass, y.mass, a, form),
        center: lerp3(x.center, y.center, a, form),
        inertia: crate::linalg::Mat3 {
            cx: lerp3(x.inertia.cx, y.inertia.cx, a, form),
            cy: lerp3(x.inertia.cy, y.inertia.cy, a, form),
            cz: lerp3(x.inertia.cz, y.inertia.cz, a, form),
        },
    }
}

fn mass_at(p: &ModeProgram, hooks: &impl ModeHooks, k: u16, from: StateId, e: u32) -> MassProps {
    let t = p.transition(k);
    let x = &p.state(from).mass;
    let y = &p.state(t.to).mass;
    let d = t.duration;
    if e >= d {
        return *y;
    }
    match &t.mass {
        MassBlend::Switch(w) => {
            if e >= w.tick(d) {
                *y
            } else {
                *x
            }
        }
        MassBlend::Curve { curve, form } => lerp_mass(x, y, alpha(curve, hooks, k, e, d), *form),
        MassBlend::Hook(h) => hooks.blend_mass(*h, k, e, d, x, y),
    }
}

fn colliders_at(p: &ModeProgram, t: &TransitionDef, from: StateId, e: u32) -> ColliderSetId {
    if e >= t.duration {
        return p.state(t.to).colliders;
    }
    t.collider_stages
        .iter()
        .rev()
        .find(|st| st.at <= e)
        .map_or(p.state(from).colliders, |st| st.set)
}

fn selection_at(p: &ModeProgram, t: &TransitionDef, from: StateId, e: u32) -> Selection {
    let d = t.duration;
    let a = p.state(from);
    let b = p.state(t.to);
    Selection {
        colliders: colliders_at(p, t, from, e),
        motion: if e >= t.motion_at.tick(d) {
            b.motion
        } else {
            a.motion
        },
        filter: if e >= t.filter_at.tick(d) {
            b.filter
        } else {
            a.filter
        },
        movement: if e >= t.movement_at.tick(d) {
            b.movement
        } else {
            a.movement
        },
    }
}

fn selection_of(p: &ModeProgram, x: StateId) -> Selection {
    let s = p.state(x);
    Selection {
        colliders: s.colliders,
        motion: s.motion,
        filter: s.filter,
        movement: s.movement,
    }
}

fn return_separation(p: &ModeProgram, body: &impl ModeBody, set: ColliderSetId, speed: f32) -> Separation {
    if body.overlap_depth(set) <= p.def().slop {
        Separation::None
    } else {
        Separation::PushOut { max_speed: speed }
    }
}

// ---- snapshot and hash -------------------------------------------------------------------------

fn motion_code(m: MotionType) -> u8 {
    m as u8
}

fn motion_from(code: u8) -> Result<MotionType, DetStateError> {
    Ok(match code {
        0 => MotionType::Dynamic,
        1 => MotionType::Kinematic,
        2 => MotionType::Static,
        3 => MotionType::Controller,
        _ => return Err(DetStateError::bad_value("motion type code out of range")),
    })
}

impl DetState for ModeState {
    const STATE_TAG: [u8; 8] = *b"RGMODE01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.fingerprint);
        w.u64(self.tick);
        match self.phase {
            Phase::Settled { state, in_state } => {
                w.u8(0);
                w.u16(state.0);
                w.u32(in_state);
            }
            Phase::Moving {
                transition,
                from,
                elapsed,
                direction,
            } => {
                w.u8(1);
                w.u16(transition);
                w.u16(from.0);
                w.u32(elapsed);
                w.u8(direction as u8);
            }
        }
        w.bool(self.pending.is_some());
        if let Some(q) = self.pending {
            w.u16(q.to.0);
            w.bool(q.held);
        }
        w.bool(self.deferral.is_some());
        if let Some(d) = self.deferral {
            w.u16(d.transition);
            w.u32(d.ticks);
        }
        let a = self.applied;
        w.u32(a.colliders.0);
        w.u8(motion_code(a.motion));
        w.u64(a.filter.category);
        w.u64(a.filter.mask);
        w.u32(a.movement.0);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let fingerprint = r.u64()?;
        let tick = r.u64()?;
        let phase = match r.u8()? {
            0 => Phase::Settled {
                state: StateId(r.u16()?),
                in_state: r.u32()?,
            },
            1 => Phase::Moving {
                transition: r.u16()?,
                from: StateId(r.u16()?),
                elapsed: r.u32()?,
                direction: match r.u8()? {
                    0 => Direction::Forward,
                    1 => Direction::Reverse,
                    _ => return Err(DetStateError::bad_value("direction code out of range")),
                },
            },
            _ => return Err(DetStateError::bad_value("phase code out of range")),
        };
        let pending = if r.bool()? {
            Some(Pending {
                to: StateId(r.u16()?),
                held: r.bool()?,
            })
        } else {
            None
        };
        let deferral = if r.bool()? {
            Some(Deferral {
                transition: r.u16()?,
                ticks: r.u32()?,
            })
        } else {
            None
        };
        let applied = Selection {
            colliders: ColliderSetId(r.u32()?),
            motion: motion_from(r.u8()?)?,
            filter: Filter {
                category: r.u64()?,
                mask: r.u64()?,
            },
            movement: MovementModelId(r.u32()?),
        };
        Ok(Self {
            fingerprint,
            tick,
            phase,
            pending,
            deferral,
            applied,
        })
    }
}

impl StateHash for ModeState {
    fn hash_into(&self, mix: &mut Mix) {
        self.fingerprint.hash_into(mix);
        self.tick.hash_into(mix);
        match self.phase {
            Phase::Settled { state, in_state } => (0u8, state, in_state).hash_into(mix),
            Phase::Moving {
                transition,
                from,
                elapsed,
                direction,
            } => {
                (1u8, transition, from).hash_into(mix);
                (elapsed, direction as u8).hash_into(mix);
            }
        }
        self.pending.map(|q| (q.to, q.held)).hash_into(mix);
        self.deferral.map(|d| (d.transition, d.ticks)).hash_into(mix);
        let a = self.applied;
        (a.colliders, a.motion, a.filter).hash_into(mix);
        a.movement.hash_into(mix);
    }
}

impl StateHash for ModeEvent {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::ExitState { state, code } => (0u8, state, code).hash_into(mix),
            Self::EnterState { state, code } => (1u8, state, code).hash_into(mix),
            Self::TransitionStarted { transition, from, to } => {
                (2u8, transition).hash_into(mix);
                (from, to).hash_into(mix);
            }
            Self::StageReached {
                transition,
                stage,
                set,
            } => {
                (3u8, transition).hash_into(mix);
                (stage, set).hash_into(mix);
            }
            Self::Interrupted {
                transition,
                request,
                action,
            } => {
                (4u8, transition).hash_into(mix);
                (request, action as u8).hash_into(mix);
            }
            Self::Resumed { transition } => (5u8, transition).hash_into(mix),
            Self::Deferred {
                transition,
                depth,
                ticks,
            } => {
                (6u8, transition).hash_into(mix);
                (depth, ticks).hash_into(mix);
            }
            Self::Refused { transition, depth } => (7u8, transition, depth).hash_into(mix),
            Self::RequestDropped { request } => (8u8, request).hash_into(mix),
            Self::TransitionFinished { transition, state } => (9u8, transition, state).hash_into(mix),
            Self::Cancelled { transition, state } => (10u8, transition, state).hash_into(mix),
            Self::ForcedSettle { state } => (11u8, state).hash_into(mix),
        }
    }
}
