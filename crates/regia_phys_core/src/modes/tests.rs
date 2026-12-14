// SPDX-License-Identifier: MPL-2.0
//! Unit tests of the mode machine: tick semantics, interruption at every phase, the overlap rules
//! against a one-axis world, closed-form blends, ordering, snapshots and validation.

use std::cell::RefCell;
use std::sync::Arc;

use super::*;
use crate::float::{det_max, det_min};
use crate::hash::StateHash;
use crate::linalg::{Mat3, Vec3};
use crate::state::{self, DetReadLimits};

const A: StateId = StateId(0);
const B: StateId = StateId(1);
const C: StateId = StateId(2);
const SMALL: ColliderSetId = ColliderSetId(10);
const BIG: ColliderSetId = ColliderSetId(20);
const THIRD: ColliderSetId = ColliderSetId(30);

fn mass(m: f32, cy: f32, i: f32) -> MassProps {
    MassProps {
        mass: m,
        center: Vec3::new(0.0, cy, 0.0),
        inertia: Mat3::diagonal(i, 2.0 * i, 3.0 * i),
    }
}

fn states() -> Vec<StateDef> {
    let mut a = StateDef::new(SMALL, mass(100.0, 0.0, 1.0));
    a.on_enter = 100;
    a.on_exit = 200;
    let mut b = StateDef::new(BIG, mass(150.0, 0.5, 4.0));
    b.motion = MotionType::Kinematic;
    b.filter = Filter { category: 2, mask: 1 };
    b.movement = MovementModelId(7);
    b.on_enter = 101;
    b.on_exit = 201;
    let mut c = StateDef::new(THIRD, mass(80.0, -0.25, 2.0));
    c.motion = MotionType::Controller;
    c.movement = MovementModelId(9);
    c.on_enter = 102;
    c.on_exit = 202;
    vec![a, b, c]
}

/// A→B (6 ticks, transition 0), A→C (2, 1), B→C (2, 2), B→A (4, 3), all request-triggered.
fn base_def() -> MachineDef {
    let mut def = MachineDef::new(states(), A);
    def.transitions.push(TransitionDef::new(Some(A), B, 6));
    def.transitions.push(TransitionDef::new(Some(A), C, 2));
    def.transitions.push(TransitionDef::new(Some(B), C, 2));
    def.transitions.push(TransitionDef::new(Some(B), A, 4));
    def
}

fn program(edit: impl FnOnce(&mut MachineDef)) -> Arc<ModeProgram> {
    let mut def = base_def();
    edit(&mut def);
    match def.compile() {
        Ok(p) => Arc::new(p),
        Err(e) => panic!("test def refused: {e}"),
    }
}

/// A machine, its body and every event with the tick it came on.
struct Run<Bd: ModeBody> {
    m: ModeMachine,
    body: Bd,
    log: Vec<(u64, ModeEvent)>,
}

impl<Bd: ModeBody> Run<Bd> {
    fn new(program: Arc<ModeProgram>, body: Bd) -> Self {
        Self {
            m: ModeMachine::new(program),
            body,
            log: Vec::new(),
        }
    }

    fn tick(&mut self, hooks: &impl ModeHooks) -> Vec<ModeEvent> {
        let mut ev = Vec::new();
        self.m.pre_step(&mut self.body, hooks, &mut ev);
        self.m.post_step(&mut self.body, hooks, &mut ev);
        let t = self.m.state().tick();
        self.log.extend(ev.iter().map(|e| (t, *e)));
        ev
    }

    fn ticks(&mut self, n: u32, hooks: &impl ModeHooks) {
        for _ in 0..n {
            self.tick(hooks);
        }
    }

    fn enters(&self) -> Vec<(u64, StateId)> {
        self.log
            .iter()
            .filter_map(|(t, e)| match e {
                ModeEvent::EnterState { state, .. } => Some((*t, *state)),
                _ => None,
            })
            .collect()
    }

    fn settled(&self) -> Option<u16> {
        match self.m.report().phase {
            PhaseReport::Settled { .. } => Some(self.m.report().state),
            PhaseReport::Moving { .. } => None,
        }
    }
}

fn rec(p: Arc<ModeProgram>) -> Run<RecordingBody> {
    Run::new(p, RecordingBody::default())
}

#[test]
fn a_request_runs_the_transition_for_its_duration_and_settles_exactly() {
    let mut r = rec(program(|_| {}));
    assert!(r.m.request(B));
    let first = r.tick(&NoHooks);
    assert_eq!(
        first,
        vec![
            ModeEvent::ExitState { state: A, code: 200 },
            ModeEvent::TransitionStarted {
                transition: 0,
                from: A,
                to: B
            },
        ]
    );
    for e in 1..6 {
        r.tick(&NoHooks);
        assert_eq!(
            r.m.report().phase,
            PhaseReport::Moving {
                transition: 0,
                to: 1,
                elapsed: e,
                duration: 6,
                direction: Direction::Forward
            }
        );
    }
    let last = r.tick(&NoHooks);
    assert_eq!(
        last,
        vec![
            ModeEvent::TransitionFinished {
                transition: 0,
                state: B
            },
            ModeEvent::EnterState { state: B, code: 101 },
        ]
    );
    assert_eq!(r.settled(), Some(1));
    assert_eq!(r.m.state().tick(), 7);
    // The settle hands over B's own values, not a blend.
    assert_eq!(r.body.mass(), Some(states()[1].mass));
    assert_eq!(r.body.colliders(), Some(BIG));
    assert!(r.body.calls.contains(&BodyCall::Motion(MotionType::Kinematic)));
    assert!(r.body.calls.contains(&BodyCall::Movement(MovementModelId(7))));
}

#[test]
fn duration_zero_settles_on_the_tick_it_starts() {
    let mut r = rec(program(|d| d.transitions[1].duration = 0));
    r.m.request(C);
    let ev = r.tick(&NoHooks);
    assert_eq!(ev.len(), 4);
    assert_eq!(ev[3], ModeEvent::EnterState { state: C, code: 102 });
    assert_eq!(r.settled(), Some(2));
    assert_eq!(r.body.colliders(), Some(THIRD));
}

#[test]
fn an_unmatched_request_is_dropped_or_kept() {
    let mut r = rec(program(|_| {}));
    r.m.request(A);
    assert_eq!(r.tick(&NoHooks), vec![ModeEvent::RequestDropped { request: A }]);
    let mut k = rec(program(|d| d.unmatched = UnmatchedRequest::Keep));
    k.m.request(A);
    assert!(k.tick(&NoHooks).is_empty());
    assert_eq!(k.m.report().pending, Some(0));
    assert!(!k.m.request(StateId(9)), "an unknown state is not recorded");
}

/// When, after the request for C made at elapsed `e` of A→B (at tick `T = 1 + e`), the machine
/// settles in what, for each interruption rule.
fn interrupt_at(rule: InterruptRule, hooks: &impl ModeHooks, e: u32) -> (u64, Vec<(u64, StateId)>) {
    let mut r = rec(program(|d| {
        d.transitions[0].interrupts = Interrupts::always(rule);
    }));
    r.m.request(B);
    r.ticks(1 + e, hooks);
    let t = r.m.state().tick();
    assert_eq!(t, u64::from(1 + e));
    r.m.request(C);
    r.ticks(20, hooks);
    (t, r.enters())
}

#[test]
fn cancel_at_every_phase_settles_back_now_then_takes_the_request() {
    for e in 0..6 {
        let (t, enters) = interrupt_at(InterruptRule::Cancel, &NoHooks, e);
        assert_eq!(enters, vec![(t + 1, A), (t + 4, C)], "elapsed {e}");
    }
}

#[test]
fn reverse_at_every_phase_runs_back_as_far_as_it_came() {
    for e in 0..6u32 {
        let (t, enters) = interrupt_at(InterruptRule::Reverse, &NoHooks, e);
        let back = t + u64::from(e.max(1));
        assert_eq!(enters, vec![(back, A), (back + 3, C)], "elapsed {e}");
    }
}

#[test]
fn finish_at_every_phase_runs_to_the_end_then_takes_the_request() {
    for e in 0..6u32 {
        let (t, enters) = interrupt_at(InterruptRule::Finish, &NoHooks, e);
        let end = t + u64::from(6 - e);
        assert_eq!(enters, vec![(end, B), (end + 3, C)], "elapsed {e}");
    }
}

#[test]
fn ignore_at_every_phase_drops_the_request() {
    for e in 0..6u32 {
        let (t, enters) = interrupt_at(InterruptRule::Ignore, &NoHooks, e);
        assert_eq!(enters, vec![(t + u64::from(6 - e), B)], "elapsed {e}");
    }
}

/// Cancels in the first half, ignores in the second.
struct HalfHooks;

impl ModeHooks for HalfHooks {
    fn interrupt(&self, _: HookId, ctx: &HookContext, _: StateId) -> InterruptAction {
        if ctx.elapsed < 3 {
            InterruptAction::Cancel
        } else {
            InterruptAction::Ignore
        }
    }
}

#[test]
fn a_hook_rule_at_every_phase_does_what_the_hook_picks() {
    for e in 0..6u32 {
        let hooked = interrupt_at(InterruptRule::Hook(HookId(1)), &HalfHooks, e);
        let rule = if e < 3 {
            InterruptRule::Cancel
        } else {
            InterruptRule::Ignore
        };
        let plain = interrupt_at(rule, &NoHooks, e);
        assert_eq!(hooked, plain, "elapsed {e}");
    }
}

#[test]
fn the_commit_point_splits_the_early_and_late_rules() {
    for e in 0..6u32 {
        let mut r = rec(program(|d| {
            d.transitions[0].interrupts = Interrupts {
                early: InterruptRule::Reverse,
                late: InterruptRule::Finish,
                commit_at: 3,
            };
        }));
        r.m.request(B);
        r.ticks(1 + e, &NoHooks);
        r.m.request(C);
        let ev = r.tick(&NoHooks);
        let want = if e < 3 {
            InterruptAction::Reverse
        } else {
            InterruptAction::Finish
        };
        assert!(ev.contains(&ModeEvent::Interrupted {
            transition: 0,
            request: C,
            action: want
        }));
    }
}

#[test]
fn a_request_for_the_to_state_turns_a_reverse_forward() {
    let mut r = rec(program(|d| {
        d.transitions[0].interrupts = Interrupts::always(InterruptRule::Reverse)
    }));
    r.m.request(B);
    r.ticks(5, &NoHooks); // elapsed 4
    r.m.request(C);
    r.tick(&NoHooks); // reverse to 3
    r.m.clear_request();
    r.tick(&NoHooks); // 2
    r.m.request(B);
    assert!(r.tick(&NoHooks).contains(&ModeEvent::Resumed { transition: 0 }));
    let PhaseReport::Moving {
        elapsed, direction, ..
    } = r.m.report().phase
    else {
        panic!("still moving")
    };
    assert_eq!((elapsed, direction), (3, Direction::Forward));
}

#[test]
fn switches_land_on_their_ticks_and_the_mass_blend_is_closed_form() {
    let p = program(|d| {
        let t = &mut d.transitions[0];
        t.collider_stages = vec![
            ColliderStage { at: 2, set: THIRD },
            ColliderStage { at: 4, set: BIG },
        ];
        t.motion_at = SwitchAt::Start;
        t.filter_at = SwitchAt::Tick(3);
        t.movement_at = SwitchAt::End;
        t.mass = MassBlend::Curve {
            curve: BlendCurve::Smooth,
            form: LerpForm::Delta,
        };
    });
    let mut r = rec(p);
    r.m.request(B);
    let (x, y) = (states()[0].mass, states()[1].mass);
    for e in 0..6u32 {
        r.body.calls.clear();
        let ev = r.tick(&NoHooks);
        let rep = r.m.report();
        let want_set = match e {
            0 | 1 => SMALL,
            2 | 3 => THIRD,
            _ => BIG,
        };
        assert_eq!(rep.colliders, want_set.0, "elapsed {e}");
        assert_eq!(rep.motion, MotionType::Kinematic, "elapsed {e}");
        assert_eq!(rep.filter.category, if e >= 3 { 2 } else { 1 }, "elapsed {e}");
        assert_eq!(rep.movement, 0, "elapsed {e}");
        if e == 2 || e == 4 {
            assert!(ev.iter().any(|v| matches!(v, ModeEvent::StageReached { .. })));
        }
        let t = e as f32 / 6.0;
        let a = (t * t) * (3.0 - 2.0 * t);
        let want = x.mass + (a * (y.mass - x.mass));
        let got = r.body.mass().map(|m| m.mass);
        assert_eq!(got.map(f32::to_bits), Some(want.to_bits()), "elapsed {e}");
        let cy = x.center.y + (a * (y.center.y - x.center.y));
        assert_eq!(r.body.mass().map(|m| m.center.y.to_bits()), Some(cy.to_bits()));
    }
}

#[test]
fn weighted_linear_and_table_blends_are_the_written_formulas() {
    let table = vec![0.0, 0.5, 0.25, 0.75, 1.0, 0.125, 1.0];
    for (curve, form) in [
        (BlendCurve::Linear, LerpForm::Weighted),
        (BlendCurve::Table(table.clone()), LerpForm::Weighted),
        (BlendCurve::Step { at: 3 }, LerpForm::Delta),
    ] {
        let c = curve.clone();
        let mut r = rec(program(move |d| {
            d.transitions[0].mass = MassBlend::Curve { curve: c, form }
        }));
        r.m.request(B);
        let (x, y) = (states()[0].mass.mass, states()[1].mass.mass);
        for e in 0..6u32 {
            r.tick(&NoHooks);
            let a = match &curve {
                BlendCurve::Linear => e as f32 / 6.0,
                BlendCurve::Table(v) => v[e as usize],
                _ => {
                    if e >= 3 {
                        1.0
                    } else {
                        0.0
                    }
                }
            };
            let want = match form {
                LerpForm::Weighted => ((1.0 - a) * x) + (a * y),
                LerpForm::Delta => x + (a * (y - x)),
            };
            assert_eq!(r.body.mass().map(|m| m.mass.to_bits()), Some(want.to_bits()));
        }
    }
}

/// `blend_mass` answers `to` from elapsed `k` on and `from` before, and notes every call.
struct SnapMass {
    k: u32,
    calls: RefCell<Vec<(HookId, u16, u32, u32)>>,
}

impl ModeHooks for SnapMass {
    fn blend_mass(
        &self,
        hook: HookId,
        transition: u16,
        elapsed: u32,
        duration: u32,
        from: &MassProps,
        to: &MassProps,
    ) -> MassProps {
        self.calls
            .borrow_mut()
            .push((hook, transition, elapsed, duration));
        if elapsed >= self.k { *to } else { *from }
    }
}

#[test]
fn a_mass_blend_hook_decides_every_moving_tick() {
    const HOOK: HookId = HookId(4);
    const K: u32 = 3;
    let p = program(|d| {
        d.transitions[0].mass = MassBlend::Hook(HOOK);
        d.transitions[0].interrupts = Interrupts::always(InterruptRule::Reverse);
    });
    let (x, y) = (states()[0].mass, states()[1].mass);
    let hooks = SnapMass {
        k: K,
        calls: RefCell::new(Vec::new()),
    };
    let mut r = Run::new(Arc::clone(&p), RecordingBody::default());
    r.m.request(B);
    for e in 0..6u32 {
        hooks.calls.borrow_mut().clear();
        r.tick(&hooks);
        let want = if e >= K { y } else { x };
        assert_eq!(r.body.mass(), Some(want), "forward, elapsed {e}");
        assert_eq!(
            *hooks.calls.borrow(),
            vec![(HOOK, 0, e, 6)],
            "forward, elapsed {e}"
        );
        // A body handed to a restored machine gets the same answer to the same question.
        hooks.calls.borrow_mut().clear();
        assert_eq!(
            synced_mass(&round_tripped(&r.m), &hooks),
            Some(want),
            "sync_body, elapsed {e}"
        );
        assert_eq!(
            *hooks.calls.borrow(),
            vec![(HOOK, 0, e, 6)],
            "sync_body, elapsed {e}"
        );
    }
    // The settle hands over the to state's own mass and does not ask.
    hooks.calls.borrow_mut().clear();
    r.tick(&hooks);
    assert_eq!(r.settled(), Some(1));
    assert_eq!(r.body.mass(), Some(y));
    assert!(hooks.calls.borrow().is_empty());
    // Reversed from elapsed 5: asked with the clock running back, `to` down to elapsed `K`.
    let mut back = Run::new(Arc::clone(&p), RecordingBody::default());
    back.m.request(B);
    back.ticks(6, &hooks);
    back.m.request(C);
    for e in (K..5).rev() {
        back.tick(&hooks);
        assert_eq!(back.body.mass(), Some(y), "reverse, elapsed {e}");
    }
    for e in (1..K).rev() {
        back.tick(&hooks);
        assert_eq!(back.body.mass(), Some(x), "reverse, elapsed {e}");
    }
    back.tick(&hooks);
    assert_eq!(back.settled(), Some(0));
    assert_eq!(back.body.mass(), Some(x));
    // A host with no hook of its own gets the from state's mass until the settle.
    let mut plain = rec(p);
    plain.m.request(B);
    for e in 0..6u32 {
        plain.tick(&NoHooks);
        assert_eq!(plain.body.mass(), Some(x), "default hook, elapsed {e}");
    }
    plain.tick(&NoHooks);
    assert_eq!(plain.body.mass(), Some(y));
}

/// A weight past 1 and a mass neither state has.
struct AsIs;

impl ModeHooks for AsIs {
    fn alpha(&self, _: HookId, _: u16, _: u32, _: u32) -> f32 {
        2.0
    }
    fn blend_mass(&self, _: HookId, _: u16, _: u32, _: u32, _: &MassProps, _: &MassProps) -> MassProps {
        MassProps::point(7.0)
    }
}

#[test]
fn a_hook_answer_reaches_the_body_as_it_is() {
    // The machine documents that it neither clamps nor checks what a hook returns, so the weight 2.0
    // lands past the to state's mass and the hook's own mass replaces the blend entirely.
    let (x, y) = (states()[0].mass.mass, states()[1].mass.mass);
    let mut curve = rec(program(|d| {
        d.transitions[0].mass = MassBlend::Curve {
            curve: BlendCurve::Hook(HookId(8)),
            form: LerpForm::Delta,
        };
    }));
    curve.m.request(B);
    curve.tick(&AsIs);
    assert_eq!(
        curve.body.mass().map(|m| m.mass.to_bits()),
        Some((x + (2.0 * (y - x))).to_bits())
    );
    let mut hook = rec(program(|d| d.transitions[0].mass = MassBlend::Hook(HookId(9))));
    hook.m.request(B);
    hook.tick(&AsIs);
    assert_eq!(hook.body.mass(), Some(MassProps::point(7.0)));
}

#[test]
fn candidates_fire_in_state_then_index_order_one_per_tick() {
    let p = program(|d| {
        d.transitions.clear();
        let mut any = TransitionDef::new(None, C, 2);
        any.trigger = Trigger::After(1);
        d.transitions.push(any); // 0: any-state, tried last
        let mut ab = TransitionDef::new(Some(A), B, 2);
        ab.trigger = Trigger::After(1);
        ab.condition = Condition::Hook(HookId(5));
        d.transitions.push(ab); // 1
        let mut ac = TransitionDef::new(Some(A), C, 3);
        ac.trigger = Trigger::After(1);
        d.transitions.push(ac); // 2
    });
    assert_eq!(p.candidates(A).collect::<Vec<_>>(), vec![1, 2, 0]);
    struct Gate(bool);
    impl ModeHooks for Gate {
        fn condition(&self, _: HookId, _: &HookContext) -> bool {
            self.0
        }
    }
    let mut open = rec(Arc::clone(&p));
    let ev = open.tick(&Gate(true));
    assert!(ev.contains(&ModeEvent::TransitionStarted {
        transition: 1,
        from: A,
        to: B
    }));
    let mut shut = rec(p);
    let ev = shut.tick(&Gate(false));
    assert!(ev.contains(&ModeEvent::TransitionStarted {
        transition: 2,
        from: A,
        to: C
    }));
}

#[test]
fn the_apply_point_picks_which_call_acts() {
    let mut r = rec(program(|d| d.apply_point = ApplyPoint::AfterStep));
    r.m.request(C);
    let mut ev = Vec::new();
    r.m.pre_step(&mut r.body, &NoHooks, &mut ev);
    assert!(ev.is_empty());
    assert_eq!(r.m.state().tick(), 0);
    r.m.post_step(&mut r.body, &NoHooks, &mut ev);
    assert_eq!(r.m.state().tick(), 1);
    assert_eq!(ev.len(), 2);
}

/// Skips tick 2 and forces C on tick 4.
struct Hatch;

impl ModeHooks for Hatch {
    fn override_step(&self, ctx: &HookContext) -> StepOverride {
        match ctx.tick {
            2 => StepOverride::Skip,
            4 => StepOverride::ForceSettle {
                state: C,
                push_out_speed: 1.0,
            },
            _ => StepOverride::Run,
        }
    }
}

#[test]
fn the_escape_hatch_skips_and_force_settles() {
    let mut r = rec(program(|_| {}));
    r.m.request(B);
    r.ticks(3, &Hatch);
    let PhaseReport::Moving { elapsed, .. } = r.m.report().phase else {
        panic!("moving")
    };
    assert_eq!(elapsed, 1, "tick 2 was skipped");
    let ev = r.tick(&Hatch);
    assert_eq!(
        ev,
        vec![
            ModeEvent::ForcedSettle { state: C },
            ModeEvent::EnterState { state: C, code: 102 }
        ]
    );
    assert_eq!(r.settled(), Some(2));
    assert_eq!(r.body.mass(), Some(states()[2].mass));
}

// ---- overlap rules against a one-axis world ------------------------------------------------------

/// A box on one axis left of a wall at `wall`: its right face is at `x + half`. The world's contact
/// solve moves it left by at most `max_speed · dt` per step when a swap handed it a push-out, the way
/// a capped contact push-out does; nothing else moves it.
#[derive(Clone, Debug)]
struct Slab {
    x: f32,
    half: f32,
    wall: f32,
    sep: Separation,
    dt: f32,
    slop: f32,
    swaps: Vec<(ColliderSetId, Separation)>,
}

fn half_of(set: ColliderSetId) -> f32 {
    match set {
        BIG => 1.0,
        THIRD => 0.75,
        _ => 0.5,
    }
}

impl Slab {
    fn new(wall: f32) -> Self {
        Self {
            x: 0.5,
            half: 0.5,
            wall,
            sep: Separation::None,
            dt: 1.0 / 60.0,
            slop: crate::constants::LINEAR_SLOP,
            swaps: Vec::new(),
        }
    }

    fn depth(&self) -> f32 {
        det_max(0.0, self.x + self.half - self.wall)
    }

    /// One contact solve; returns how far it moved the box.
    fn solve(&mut self) -> f32 {
        let depth = self.depth();
        match self.sep {
            Separation::PushOut { max_speed } if depth > self.slop => {
                let dx = det_min(depth - self.slop, max_speed * self.dt);
                self.x -= dx;
                dx
            }
            _ => 0.0,
        }
    }
}

impl ModeBody for Slab {
    fn overlap_depth(&self, set: ColliderSetId) -> f32 {
        det_max(0.0, self.x + half_of(set) - self.wall)
    }
    fn set_colliders(&mut self, set: ColliderSetId, separation: Separation) {
        self.half = half_of(set);
        self.sep = separation;
        self.swaps.push((set, separation));
    }
    fn set_mass(&mut self, _: &MassProps) {}
    fn set_motion(&mut self, _: MotionType) {}
    fn set_filter(&mut self, _: Filter) {}
    fn set_movement(&mut self, _: MovementModelId) {}
}

fn slab_run(edit: impl FnOnce(&mut TransitionDef), wall: f32) -> Run<Slab> {
    Run::new(program(|d| edit(&mut d.transitions[0])), Slab::new(wall))
}

#[test]
fn accept_swaps_and_the_contact_solve_separates_at_the_push_out_cap_without_crossing() {
    let speed = 2.0;
    let mut r = slab_run(
        |t| {
            t.duration = 4;
            t.overlap = OverlapRule::Accept {
                push_out_speed: speed,
            };
        },
        1.2,
    );
    r.m.request(B);
    let mut max_dx = 0.0f32;
    let mut steps_pushing = 0;
    for _ in 0..120 {
        r.tick(&NoHooks);
        let x_before = r.body.x;
        let dx = r.body.solve();
        assert_eq!(r.body.x, x_before - dx, "only the contact solve moves the body");
        max_dx = det_max(max_dx, dx);
        if dx > 0.0 {
            steps_pushing += 1;
        }
        assert!(r.body.x < r.body.wall, "the centre never crosses the wall");
    }
    assert_eq!(r.settled(), Some(1));
    assert_eq!(
        r.body.swaps,
        vec![(BIG, Separation::PushOut { max_speed: speed })]
    );
    assert!(max_dx <= speed * r.body.dt, "push-out capped: {max_dx}");
    // 0.3 m deep less the slop at 2 m/s · 1/60 s is at least nine steps.
    assert!(steps_pushing >= 9, "separated over {steps_pushing} steps");
    assert!(r.body.depth() <= r.body.slop + 1e-6);
}

#[test]
fn refuse_before_the_start_skips_the_transition() {
    let mut r = slab_run(
        |t| {
            t.collider_stages = vec![ColliderStage { at: 0, set: BIG }];
            t.overlap = OverlapRule::Refuse;
        },
        1.2,
    );
    r.m.request(B);
    let ev = r.tick(&NoHooks);
    assert!(matches!(ev[0], ModeEvent::Refused { transition: 0, depth } if depth > 0.29));
    assert_eq!(ev[1], ModeEvent::RequestDropped { request: B });
    assert_eq!(r.settled(), Some(0));
    assert!(r.body.swaps.is_empty());
}

#[test]
fn refuse_mid_way_cancels_or_reverses() {
    for (rule, back_tick) in [(RefusedMidRule::Cancel, 3), (RefusedMidRule::Reverse, 4)] {
        let mut r = slab_run(
            |t| {
                t.collider_stages = vec![ColliderStage { at: 2, set: BIG }];
                t.overlap = OverlapRule::Refuse;
                t.refused_mid = rule;
            },
            1.2,
        );
        r.m.request(B);
        r.ticks(10, &NoHooks);
        assert_eq!(r.enters(), vec![(back_tick, A)], "{rule:?}");
        assert!(
            r.log
                .iter()
                .any(|(t, e)| *t == 3 && matches!(e, ModeEvent::Refused { .. }))
        );
        assert!(r.body.swaps.is_empty(), "the refused set never reached the world");
    }
}

#[test]
fn defer_holds_the_clock_until_the_space_clears() {
    let mut r = slab_run(
        |t| {
            t.duration = 4;
            t.collider_stages = vec![ColliderStage { at: 2, set: BIG }];
            t.overlap = OverlapRule::Defer { max_ticks: 5 };
        },
        1.2,
    );
    r.m.request(B);
    r.ticks(5, &NoHooks); // ticks 3, 4, 5 deferred at elapsed 1
    assert_eq!(r.m.report().deferred_ticks, 3);
    let PhaseReport::Moving { elapsed, .. } = r.m.report().phase else {
        panic!("moving")
    };
    assert_eq!(elapsed, 1);
    r.body.wall = 10.0;
    r.ticks(10, &NoHooks);
    assert_eq!(r.enters(), vec![(8, B)], "settles three ticks late");
    assert_eq!(r.body.swaps, vec![(BIG, Separation::None)]);
    let deferred: Vec<u32> = r
        .log
        .iter()
        .filter_map(|(_, e)| match e {
            ModeEvent::Deferred { ticks, .. } => Some(*ticks),
            _ => None,
        })
        .collect();
    assert_eq!(deferred, vec![1, 2, 3]);
}

#[test]
fn reverse_clears_active_deferral() {
    let mut r = slab_run(
        |t| {
            t.duration = 6;
            t.collider_stages = vec![ColliderStage { at: 3, set: BIG }];
            t.overlap = OverlapRule::Defer { max_ticks: 5 };
            t.interrupts = Interrupts::always(InterruptRule::Reverse);
        },
        1.2,
    );
    r.m.request(B);
    // Tick 1 starts at e=0; ticks 2,3 advance to e=1,2; ticks 4,5 defer at e=2 probing stage at 3.
    r.ticks(5, &NoHooks);
    assert_eq!(r.m.report().deferred_ticks, 2);
    // Interrupting with Reverse moves back to e=1 and clears the deferral counter.
    r.m.request(A);
    r.tick(&NoHooks);
    assert_eq!(r.m.report().deferred_ticks, 0);
    assert!(matches!(
        r.m.report().phase,
        PhaseReport::Moving {
            elapsed: 1,
            direction: Direction::Reverse,
            ..
        }
    ));
    // Resuming forward back into the blocked stage starts deferral fresh at 1.
    r.m.request(B);
    r.ticks(2, &NoHooks); // tick 7: e=2; tick 8: probes stage at 3 -> deferred 1
    assert_eq!(r.m.report().deferred_ticks, 1);
}

#[test]
fn defer_refuses_after_its_limit() {
    let mut r = slab_run(
        |t| {
            t.collider_stages = vec![ColliderStage { at: 0, set: BIG }];
            t.overlap = OverlapRule::Defer { max_ticks: 3 };
        },
        1.2,
    );
    r.m.request(B);
    r.ticks(3, &NoHooks);
    assert_eq!(r.m.report().pending, Some(1), "a deferred request stays pending");
    let ev = r.tick(&NoHooks);
    assert!(matches!(ev[0], ModeEvent::Refused { .. }));
    assert_eq!(ev[1], ModeEvent::RequestDropped { request: B });
    assert!(r.body.swaps.is_empty());
}

/// Defers twice, then accepts at 3 m/s.
struct TwiceThenAccept;

impl ModeHooks for TwiceThenAccept {
    fn overlap(&self, _: HookId, _: &HookContext, q: &OverlapQuery) -> OverlapDecision {
        if q.deferred < 2 {
            OverlapDecision::Defer
        } else {
            OverlapDecision::Accept { push_out_speed: 3.0 }
        }
    }
}

#[test]
fn a_hook_overlap_rule_decides_each_probe() {
    let mut r = slab_run(
        |t| {
            t.collider_stages = vec![ColliderStage { at: 0, set: BIG }];
            t.overlap = OverlapRule::Hook(HookId(2));
        },
        1.2,
    );
    r.m.request(B);
    r.ticks(3, &TwiceThenAccept);
    assert_eq!(r.body.swaps, vec![(BIG, Separation::PushOut { max_speed: 3.0 })]);
    assert!(
        r.log
            .iter()
            .any(|(t, e)| *t == 3 && matches!(e, ModeEvent::TransitionStarted { .. }))
    );
}

#[test]
fn a_swap_back_is_always_taken_with_the_return_push_out() {
    // A's own set is THIRD; transition 0 swaps to SMALL at once, then the space THIRD needs fills.
    let p = program(|d| {
        d.states[0].colliders = THIRD;
        let t = &mut d.transitions[0];
        t.collider_stages = vec![ColliderStage { at: 0, set: SMALL }];
        t.interrupts = Interrupts::always(InterruptRule::Cancel);
        t.return_push_speed = 0.5;
    });
    let mut back = Run::new(p, Slab::new(10.0));
    back.body.half = half_of(THIRD);
    back.m.request(B);
    back.ticks(2, &NoHooks);
    back.body.wall = 1.0; // THIRD (half 0.75) at x 0.5 now overlaps 0.25
    back.m.request(C);
    back.tick(&NoHooks);
    assert_eq!(
        back.body.swaps,
        vec![
            (SMALL, Separation::None),
            (THIRD, Separation::PushOut { max_speed: 0.5 })
        ]
    );
    assert_eq!(back.settled(), Some(0));
}

// ---- snapshots, replay, hashes ------------------------------------------------------------------

/// Pure hooks for the scenario: a timed trigger, an elapsed-gated interrupt, a hook curve.
struct ScenarioHooks;

impl ModeHooks for ScenarioHooks {
    fn trigger(&self, _: HookId, ctx: &HookContext) -> bool {
        ctx.in_state >= 7
    }
    fn interrupt(&self, _: HookId, ctx: &HookContext, _: StateId) -> InterruptAction {
        if ctx.elapsed < 2 {
            InterruptAction::Reverse
        } else {
            InterruptAction::Finish
        }
    }
    fn alpha(&self, _: HookId, _: u16, e: u32, d: u32) -> f32 {
        let t = e as f32 / d as f32;
        t * t
    }
}

fn scenario_program() -> Arc<ModeProgram> {
    program(|d| {
        let t0 = &mut d.transitions[0];
        t0.duration = 8;
        t0.collider_stages = vec![
            ColliderStage { at: 3, set: THIRD },
            ColliderStage { at: 6, set: BIG },
        ];
        t0.overlap = OverlapRule::Defer { max_ticks: 4 };
        t0.interrupts = Interrupts {
            early: InterruptRule::Hook(HookId(1)),
            late: InterruptRule::Cancel,
            commit_at: 5,
        };
        t0.mass = MassBlend::Curve {
            curve: BlendCurve::Hook(HookId(3)),
            form: LerpForm::Weighted,
        };
        t0.motion_at = SwitchAt::Tick(4);
        let t2 = &mut d.transitions[2];
        t2.trigger = Trigger::Hook(HookId(0));
        t2.overlap = OverlapRule::Accept { push_out_speed: 1.5 };
        t2.collider_stages = vec![ColliderStage { at: 0, set: THIRD }];
        let mut back = TransitionDef::new(None, A, 5);
        back.trigger = Trigger::After(9);
        back.mass = MassBlend::Switch(SwitchAt::Tick(2));
        back.interrupts = Interrupts::always(InterruptRule::Reverse);
        d.transitions.push(back);
    })
}

/// The scenario's inputs before machine tick `t`: a deferred stage (ticks 8-10), a hook trigger
/// accepted with a push-out (20), an any-state transition reversed and cancelled (31-39), a hook
/// interrupt reversing at elapsed 1 (62) and a late cancel whose way back pushes out (86).
fn scenario_input(t: u64, m: &mut ModeMachine, body: &mut RecordingBody) {
    match t {
        2 | 30 | 60 | 80 => {
            m.request(B);
        }
        5 | 36 | 47 | 62 | 86 => {
            m.request(C);
        }
        7 => body.set_depth(BIG, 0.2),
        11 => body.set_depth(BIG, 0.0),
        18 => body.set_depth(THIRD, 0.4),
        25 => body.set_depth(THIRD, 0.0),
        84 => body.set_depth(SMALL, 0.3),
        _ => {}
    }
}

const SCENARIO_TICKS: u64 = 90;

fn run_scenario_from(run: &mut Run<RecordingBody>, until: u64) {
    while run.m.state().tick() < until {
        let t = run.m.state().tick() + 1;
        scenario_input(t, &mut run.m, &mut run.body);
        run.tick(&ScenarioHooks);
    }
}

fn digest(run: &Run<RecordingBody>) -> (u64, u64, u64) {
    let events: Vec<ModeEvent> = run.log.iter().map(|(_, e)| *e).collect();
    (
        run.m.state().state_hash(),
        run.body.state_hash(),
        events.state_hash(),
    )
}

#[test]
fn the_scenario_visits_every_kind_of_step() {
    let mut run = rec(scenario_program());
    run_scenario_from(&mut run, SCENARIO_TICKS);
    let has = |f: &dyn Fn(&ModeEvent) -> bool| run.log.iter().any(|(_, e)| f(e));
    assert!(has(&|e| matches!(e, ModeEvent::Deferred { .. })));
    assert!(has(&|e| matches!(
        e,
        ModeEvent::Interrupted {
            action: InterruptAction::Reverse,
            ..
        }
    )));
    assert!(has(&|e| matches!(e, ModeEvent::Cancelled { .. })));
    assert!(has(&|e| matches!(e, ModeEvent::StageReached { .. })));
    assert!(has(&|e| matches!(e, ModeEvent::TransitionFinished { .. })));
    assert!(
        run.body
            .calls
            .iter()
            .any(|c| matches!(c, BodyCall::Colliders(_, Separation::PushOut { .. })))
    );
}

#[test]
fn replay_is_deterministic() {
    let mut a = rec(scenario_program());
    let mut b = rec(scenario_program());
    run_scenario_from(&mut a, SCENARIO_TICKS);
    run_scenario_from(&mut b, SCENARIO_TICKS);
    assert_eq!(digest(&a), digest(&b));
    assert_eq!(a.log, b.log);
}

#[test]
fn restore_then_step_equals_the_straight_run_at_every_tick() {
    let mut straight = rec(scenario_program());
    run_scenario_from(&mut straight, SCENARIO_TICKS);
    let (want_state, want_body, _) = digest(&straight);
    for cut in 0..SCENARIO_TICKS {
        let mut head = rec(scenario_program());
        run_scenario_from(&mut head, cut);
        let bytes = match state::snapshot(head.m.state(), cut) {
            Ok(b) => b,
            Err(e) => panic!("snapshot at {cut}: {e}"),
        };
        let (tick, restored): (u64, ModeState) = match state::restore(&bytes) {
            Ok(v) => v,
            Err(e) => panic!("restore at {cut}: {e}"),
        };
        assert_eq!(tick, cut);
        assert_eq!(&restored, head.m.state());
        assert_eq!(restored.state_hash(), head.m.state().state_hash());
        let m = match ModeMachine::from_state(scenario_program(), restored) {
            Ok(m) => m,
            Err(e) => panic!("from_state at {cut}: {e}"),
        };
        let mut tail = Run {
            m,
            body: head.body.clone(),
            log: head.log.clone(),
        };
        run_scenario_from(&mut tail, SCENARIO_TICKS);
        assert_eq!(tail.m.state().state_hash(), want_state, "cut at {cut}");
        assert_eq!(tail.body.state_hash(), want_body, "cut at {cut}");
        assert_eq!(tail.log, straight.log, "cut at {cut}");
    }
}

/// The machine as a host gets it back: its state through the snapshot frame and back into a machine
/// under the same program.
fn round_tripped(m: &ModeMachine) -> ModeMachine {
    let bytes = match state::snapshot(m.state(), m.state().tick()) {
        Ok(b) => b,
        Err(e) => panic!("snapshot: {e}"),
    };
    let (_, restored): (_, ModeState) = match state::restore(&bytes) {
        Ok(v) => v,
        Err(e) => panic!("restore: {e}"),
    };
    match ModeMachine::from_state(Arc::clone(m.program()), restored) {
        Ok(m) => m,
        Err(e) => panic!("from_state: {e}"),
    }
}

/// The mass [`ModeMachine::sync_body`] hands a fresh body.
fn synced_mass(m: &ModeMachine, hooks: &impl ModeHooks) -> Option<MassProps> {
    let mut body = RecordingBody::default();
    m.sync_body(&mut body, hooks);
    body.mass()
}

/// The last value of each kind a body was handed; `initial`'s own before the first call of a kind.
struct Handed {
    colliders: ColliderSetId,
    motion: MotionType,
    filter: Filter,
    movement: MovementModelId,
    mass: MassProps,
}

fn last_handed(body: &RecordingBody, initial: &StateDef) -> Handed {
    let mut h = Handed {
        colliders: initial.colliders,
        motion: initial.motion,
        filter: initial.filter,
        movement: initial.movement,
        mass: initial.mass,
    };
    for c in &body.calls {
        match *c {
            BodyCall::Colliders(s, _) => h.colliders = s,
            BodyCall::Mass(m) => h.mass = m,
            BodyCall::Motion(m) => h.motion = m,
            BodyCall::Filter(f) => h.filter = f,
            BodyCall::Movement(m) => h.movement = m,
        }
    }
    h
}

#[test]
fn sync_body_hands_a_restored_machine_the_straight_runs_last_mass_and_selections() {
    let p = scenario_program();
    let def = p.def();
    let initial = &def.states[usize::from(def.initial.0)];
    let mut straight = rec(Arc::clone(&p));
    let mut blended_cuts = 0usize;
    for cut in 0..=SCENARIO_TICKS {
        if cut > 0 {
            let t = straight.m.state().tick() + 1;
            scenario_input(t, &mut straight.m, &mut straight.body);
            straight.tick(&ScenarioHooks);
        }
        assert_eq!(straight.m.state().tick(), cut);
        let m = round_tripped(&straight.m);
        let mut fresh = RecordingBody::default();
        m.sync_body(&mut fresh, &ScenarioHooks);
        let want = last_handed(&straight.body, initial);
        assert_eq!(
            fresh.calls,
            vec![
                BodyCall::Colliders(want.colliders, Separation::None),
                BodyCall::Motion(want.motion),
                BodyCall::Filter(want.filter),
                BodyCall::Movement(want.movement),
                BodyCall::Mass(want.mass),
            ],
            "cut {cut}"
        );
        // The mass is the same bits, not merely an equal value.
        let bits = |mass: MassProps| {
            (
                mass.mass.to_bits(),
                mass.center.state_hash(),
                mass.inertia.state_hash(),
            )
        };
        let got = fresh.mass().map(bits);
        assert_eq!(got, Some(bits(want.mass)), "cut {cut}");
        // Count the cuts that prove the moving phase is covered: past elapsed 0, the mass is
        // neither endpoint's own.
        if let PhaseReport::Moving {
            transition, elapsed, ..
        } = straight.m.report().phase
            && elapsed > 0
        {
            let from = def.states[usize::from(straight.m.report().state)].mass;
            let to = def.states[usize::from(def.transitions[usize::from(transition)].to.0)].mass;
            if got != Some(bits(from)) && got != Some(bits(to)) {
                blended_cuts += 1;
            }
        }
    }
    assert!(
        blended_cuts >= 7,
        "the first A to B run alone blends at elapsed 1 to 7: {blended_cuts} blended cuts"
    );
}

#[test]
fn a_state_from_another_program_or_out_of_range_is_refused() {
    let mut run = rec(scenario_program());
    run_scenario_from(&mut run, 20);
    let saved = run.m.state().clone();
    let other = program(|d| d.transitions[0].duration = 7);
    assert_eq!(
        ModeMachine::from_state(other, saved.clone()).err(),
        Some(ModeDefError::StateMismatch)
    );
    let mut bytes = match state::to_bytes(&saved) {
        Ok(b) => b,
        Err(e) => panic!("{e}"),
    };
    bytes[16] = 9; // phase code
    let err = state::from_bytes::<ModeState>(&bytes, DetReadLimits::DEFAULT).err();
    assert_eq!(err.map(|e| e.code()), Some("bad_value"));
}

#[test]
fn the_hash_folds_the_program_fingerprint() {
    let a = ModeMachine::new(program(|_| {}));
    let b = ModeMachine::new(program(|d| d.slop = 0.01));
    assert_ne!(a.state().state_hash(), b.state().state_hash());
    assert_ne!(a.program().fingerprint(), b.program().fingerprint());
}

// ---- validation -----------------------------------------------------------------------------------

#[test]
fn validation_codes() {
    let code = |edit: &dyn Fn(&mut MachineDef)| {
        let mut d = base_def();
        edit(&mut d);
        d.validate().err().map(ModeDefError::code)
    };
    assert_eq!(code(&|_| {}), None);
    assert_eq!(code(&|d| d.states.clear()), Some("no_states"));
    assert_eq!(code(&|d| d.initial = StateId(3)), Some("bad_initial"));
    assert_eq!(code(&|d| d.slop = -1.0), Some("bad_slop"));
    assert_eq!(code(&|d| d.slop = f32::NAN), Some("bad_slop"));
    assert_eq!(code(&|d| d.states[1].mass.mass = -1.0), Some("bad_mass"));
    assert_eq!(
        code(&|d| d.states[1].mass.center.x = f32::INFINITY),
        Some("bad_mass")
    );
    assert_eq!(code(&|d| d.transitions[0].to = StateId(5)), Some("bad_state"));
    assert_eq!(
        code(&|d| d.transitions[0].from = Some(B)),
        Some("self_transition")
    );
    assert_eq!(
        code(&|d| d.transitions[0].duration = MAX_DURATION + 1),
        Some("duration_too_long")
    );
    assert_eq!(
        code(&|d| d.transitions[0].interrupts.commit_at = 7),
        Some("commit_out_of_range")
    );
    let stage = |at| ColliderStage { at, set: BIG };
    assert_eq!(
        code(&|d| d.transitions[0].collider_stages = vec![stage(6)]),
        Some("stage_out_of_range")
    );
    assert_eq!(
        code(&|d| d.transitions[0].collider_stages = vec![stage(3), stage(3)]),
        Some("stages_not_ascending")
    );
    assert_eq!(
        code(&|d| d.transitions[0].motion_at = SwitchAt::Tick(7)),
        Some("switch_out_of_range")
    );
    assert_eq!(
        code(&|d| d.transitions[0].mass = MassBlend::Switch(SwitchAt::Tick(9))),
        Some("switch_out_of_range")
    );
    assert_eq!(
        code(&|d| d.transitions[0].mass = MassBlend::Curve {
            curve: BlendCurve::Table(vec![0.0; 6]),
            form: LerpForm::Weighted
        }),
        Some("table_length")
    );
    assert_eq!(
        code(&|d| d.transitions[0].mass = MassBlend::Curve {
            curve: BlendCurve::Table(vec![f32::NAN; 7]),
            form: LerpForm::Weighted
        }),
        Some("bad_alpha_table")
    );
    // A weight outside [0, 1] is refused like one that is not finite: under either lerp form it
    // puts a mass that is not finite, or outside the two states' range, on the body mid-transition.
    for bad in [f32::MAX, -1.0] {
        assert_eq!(
            code(&|d| {
                d.transitions[0].mass = MassBlend::Curve {
                    curve: BlendCurve::Table(vec![bad; 7]),
                    form: LerpForm::Weighted,
                }
            }),
            Some("bad_alpha_table"),
            "a table of {bad}"
        );
    }
    assert_eq!(
        code(&|d| d.transitions[0].overlap = OverlapRule::Accept { push_out_speed: 0.0 }),
        Some("bad_push_speed")
    );
    assert_eq!(
        code(&|d| d.transitions[0].return_push_speed = f32::NAN),
        Some("bad_push_speed")
    );
    let mut d = base_def();
    d.transitions[2].duration = MAX_DURATION + 1;
    let e = d.validate().err();
    assert_eq!(
        e.map(|e| e.to_string()),
        Some("duration_too_long: transition 2".to_owned())
    );
}

/// What [`MachineDef::validate`] says about a weighted table on transition 0 (duration 6).
fn table_verdict(entries: Vec<f32>) -> &'static str {
    let mut d = base_def();
    d.transitions[0].mass = MassBlend::Curve {
        curve: BlendCurve::Table(entries),
        form: LerpForm::Weighted,
    };
    d.validate().map_or_else(|e| e.code(), |()| "accepted")
}

#[test]
fn an_alpha_table_entry_outside_the_unit_interval_is_refused() {
    // The ends of the closed interval are weights; anything past them, and anything not finite,
    // is not. The whole list is compared at once so one refusal lost shows on its own line.
    let largest_below_one = 1.0 - f32::EPSILON / 2.0;
    // A NaN equals nothing, so its case stands on its own.
    assert_eq!(table_verdict(vec![f32::NAN; 7]), "bad_alpha_table");
    let cases = [
        (vec![f32::MAX; 7], "bad_alpha_table"),
        (vec![-1.0; 7], "bad_alpha_table"),
        (vec![0.0, 0.5, 1.0, f32::MAX, 0.25, 0.75, 1.0], "bad_alpha_table"),
        (vec![0.0, 0.5, 1.0, -1.0, 0.25, 0.75, 1.0], "bad_alpha_table"),
        (vec![1.0 + f32::EPSILON; 7], "bad_alpha_table"),
        (vec![-f32::from_bits(1); 7], "bad_alpha_table"),
        (vec![f32::INFINITY; 7], "bad_alpha_table"),
        (vec![f32::NEG_INFINITY; 7], "bad_alpha_table"),
        (vec![0.0; 7], "accepted"),
        (vec![1.0; 7], "accepted"),
        (vec![largest_below_one; 7], "accepted"),
        (vec![f32::from_bits(1); 7], "accepted"),
    ];
    let got: Vec<(Vec<f32>, &str)> = cases
        .iter()
        .map(|(v, _)| (v.clone(), table_verdict(v.clone())))
        .collect();
    assert_eq!(got, cases);
}

/// A mass a state could have carried: every value finite, the mass itself at least 0.
fn mass_is_valid(m: &MassProps) -> bool {
    m.mass.is_finite()
        && m.mass >= 0.0
        && m.center.is_finite()
        && m.inertia.cx.is_finite()
        && m.inertia.cy.is_finite()
        && m.inertia.cz.is_finite()
}

#[test]
fn a_compiled_mass_rule_never_hands_the_body_a_mass_that_is_not_finite_or_negative() {
    // Whatever compiles runs; a def that does not compile hands nothing to the body. Six tables hold
    // weights in [0, 1] and three do not.
    let one_below = 1.0 - f32::EPSILON / 2.0;
    let tables: [Vec<f32>; 9] = [
        vec![0.0; 7],
        vec![1.0; 7],
        vec![0.5; 7],
        vec![0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0],
        vec![f32::from_bits(1); 7],
        vec![one_below; 7],
        vec![f32::MAX; 7],
        vec![-1.0; 7],
        vec![0.0, 0.5, 1.0, 2.0, 0.25, 0.75, 1.0],
    ];
    let curves = |table: &Vec<f32>| {
        [
            BlendCurve::Linear,
            BlendCurve::Smooth,
            BlendCurve::Step { at: 3 },
            BlendCurve::Table(table.clone()),
        ]
    };
    let (mut compiled, mut refused) = (0usize, 0usize);
    for form in [LerpForm::Weighted, LerpForm::Delta] {
        for table in &tables {
            for curve in curves(table) {
                let label = format!("{form:?} {curve:?}");
                let mut def = base_def();
                def.transitions[0].mass = MassBlend::Curve { curve, form };
                let p = match def.compile() {
                    Ok(p) => Arc::new(p),
                    Err(_) => {
                        refused += 1;
                        continue;
                    }
                };
                compiled += 1;
                let mut r = rec(Arc::clone(&p));
                r.m.request(B);
                for e in 0..7u32 {
                    r.tick(&NoHooks);
                    let m = r.body.mass().expect("every tick of a transition sets the mass");
                    assert!(mass_is_valid(&m), "{label}, elapsed {e}: mass {}", m.mass);
                    let synced = synced_mass(&round_tripped(&r.m), &NoHooks);
                    assert!(
                        synced.is_some_and(|m| mass_is_valid(&m)),
                        "{label}, sync_body at elapsed {e}"
                    );
                }
            }
        }
    }
    assert_eq!((compiled, refused), (66, 6));
}
