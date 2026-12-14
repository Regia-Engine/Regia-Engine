// SPDX-License-Identifier: MPL-2.0
//! Det-golden of the timed mode machine (ADR-14258): four bodies, each with its own copy of one
//! program, stepped 240 ticks in ascending body id under a fixed input script, once in
//! [`Mode::Strict`] (the floating-point guard before every step) and once in [`Mode::Fast`]. Both
//! runs fold every machine state, every body call (the blended mass bits included) and every event
//! into one hash; the two must agree with each other and with the locked value.

use std::collections::BTreeSet;
use std::sync::Arc;

use regia_phys_core::linalg::{Mat3, Vec3};
use regia_phys_core::modes::{
    BlendCurve, ColliderSetId, ColliderStage, HookContext, HookId, InterruptAction, InterruptRule,
    Interrupts, LerpForm, MachineDef, MassBlend, MassProps, ModeEvent, ModeHooks, ModeMachine, ModeProgram,
    MotionType, OverlapRule, RecordingBody, RefusedMidRule, StateDef, StateId, SwitchAt, TransitionDef,
    Trigger,
};
use regia_phys_core::{Mode, StateHash};

const BODIES: u64 = 4;
const TICKS: u64 = 240;

/// The x86_64 Linux value; every target must print the same.
const LOCKED: u64 = 0xfd82_b68a_b2a1_57b4;

fn mass(m: f32, cy: f32, i: f32) -> MassProps {
    MassProps {
        mass: m,
        center: Vec3::new(0.1, cy, -0.2),
        inertia: Mat3::diagonal(i, 1.5 * i, 0.75 * i),
    }
}

fn program() -> Arc<ModeProgram> {
    let mut packed = StateDef::new(ColliderSetId(1), mass(900.0, 0.4, 310.0));
    packed.on_enter = 1;
    let mut deployed = StateDef::new(ColliderSetId(2), mass(1150.0, 0.15, 720.0));
    deployed.motion = MotionType::Static;
    deployed.on_enter = 2;
    let mut walking = StateDef::new(ColliderSetId(3), mass(870.0, 0.9, 280.0));
    walking.motion = MotionType::Controller;
    walking.on_enter = 3;
    let mut def = MachineDef::new(vec![packed, deployed, walking], StateId(0));

    let mut deploy = TransitionDef::new(Some(StateId(0)), StateId(1), 45);
    deploy.collider_stages = vec![
        ColliderStage {
            at: 10,
            set: ColliderSetId(4),
        },
        ColliderStage {
            at: 30,
            set: ColliderSetId(5),
        },
    ];
    deploy.mass = MassBlend::Curve {
        curve: BlendCurve::Smooth,
        form: LerpForm::Weighted,
    };
    deploy.motion_at = SwitchAt::Tick(20);
    deploy.overlap = OverlapRule::Defer { max_ticks: 6 };
    deploy.refused_mid = RefusedMidRule::Reverse;
    deploy.interrupts = Interrupts {
        early: InterruptRule::Reverse,
        late: InterruptRule::Hook(HookId(1)),
        commit_at: 25,
    };
    def.transitions.push(deploy);

    let mut pack = TransitionDef::new(Some(StateId(1)), StateId(0), 30);
    pack.mass = MassBlend::Curve {
        curve: BlendCurve::Linear,
        form: LerpForm::Delta,
    };
    pack.overlap = OverlapRule::Accept { push_out_speed: 2.5 };
    def.transitions.push(pack);

    let mut stand = TransitionDef::new(Some(StateId(0)), StateId(2), 12);
    stand.mass = MassBlend::Curve {
        curve: BlendCurve::Hook(HookId(2)),
        form: LerpForm::Delta,
    };
    stand.interrupts = Interrupts::always(InterruptRule::Cancel);
    def.transitions.push(stand);

    let mut sit = TransitionDef::new(None, StateId(0), 9);
    sit.trigger = Trigger::After(70);
    sit.mass = MassBlend::Switch(SwitchAt::Tick(4));
    def.transitions.push(sit);

    match def.compile() {
        Ok(p) => Arc::new(p),
        Err(e) => panic!("golden def refused: {e}"),
    }
}

struct Hooks;

impl ModeHooks for Hooks {
    fn interrupt(&self, _: HookId, ctx: &HookContext, _: StateId) -> InterruptAction {
        if ctx.elapsed < 35 {
            InterruptAction::Finish
        } else {
            InterruptAction::Cancel
        }
    }

    fn alpha(&self, _: HookId, _: u16, elapsed: u32, duration: u32) -> f32 {
        let t = elapsed as f32 / duration as f32;
        (t * t) * t
    }
}

/// Body `b`'s inputs before tick `t`: requests and overlap depths, staggered per body.
fn input(b: u64, t: u64, m: &mut ModeMachine, body: &mut RecordingBody) {
    let s = t + 13 * b;
    match s % 97 {
        3 => {
            m.request(StateId(1));
        }
        19 if b.is_multiple_of(2) => {
            m.request(StateId(2));
        }
        41 => {
            m.request(StateId(0));
        }
        // Bodies 2 and 3 never stand here, so they are packed when their deploy request comes.
        58 if b < 2 => {
            m.request(StateId(2));
        }
        _ => {}
    }
    // The deploy's first stage (set 4, elapsed 10) meets a deep overlap from cycle tick 10 until
    // 16 + 3b: bodies 0 and 1 defer and then swap, bodies 2 and 3 pass the deferral limit and reverse.
    let phase = s % 97;
    if phase == 10 {
        body.set_depth(ColliderSetId(4), 0.03 * (b + 1) as f32);
    } else if phase == 16 + 3 * b {
        body.set_depth(ColliderSetId(4), 0.0);
    }
    match s % 61 {
        33 => body.set_depth(ColliderSetId(1), 0.2),
        50 => body.set_depth(ColliderSetId(1), 0.001),
        _ => {}
    }
}

/// The run's hash and the names of the event kinds it emitted.
fn run(mode: Mode) -> (u64, BTreeSet<String>) {
    let p = program();
    let mut bodies: Vec<(ModeMachine, RecordingBody, Vec<ModeEvent>)> = (0..BODIES)
        .map(|_| {
            (
                ModeMachine::new(Arc::clone(&p)),
                RecordingBody::default(),
                Vec::new(),
            )
        })
        .collect();
    for _ in 0..TICKS {
        let _guard = mode.enter_step();
        for (b, (m, body, events)) in (0u64..).zip(bodies.iter_mut()) {
            let t = m.state().tick() + 1;
            input(b, t, m, body);
            m.pre_step(body, &Hooks, events);
            m.post_step(body, &Hooks, events);
        }
    }
    let words: Vec<(u64, u64, u64)> = bodies
        .iter()
        .map(|(m, body, events)| (m.state().state_hash(), body.state_hash(), events.state_hash()))
        .collect();
    let kinds = bodies
        .iter()
        .flat_map(|(_, _, events)| events.iter())
        .map(|e| {
            let name = format!("{e:?}");
            name.split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    (words.state_hash(), kinds)
}

/// The event kinds the script must reach, so the hash covers timed runs, stages, interruption,
/// deferral, refusal and dropped requests rather than idle machines. The script does not reach
/// `Resumed` or `ForcedSettle`; the unit tests cover both.
const REQUIRED_KINDS: [&str; 10] = [
    "TransitionStarted",
    "StageReached",
    "Interrupted",
    "Deferred",
    "Refused",
    "RequestDropped",
    "TransitionFinished",
    "Cancelled",
    "ExitState",
    "EnterState",
];

#[test]
fn modes_golden() {
    let (strict, kinds) = run(Mode::Strict);
    let (fast, _) = run(Mode::Fast);
    println!("regia-modes-golden kinds={kinds:?}");
    for kind in REQUIRED_KINDS {
        assert!(kinds.contains(kind), "the golden script never emits {kind}");
    }
    println!(
        "regia-modes-golden target={}-{} strict={strict:016x} fast={fast:016x}",
        std::env::consts::ARCH,
        std::env::consts::OS
    );
    assert_eq!(
        strict, fast,
        "Strict and Fast must step a mode machine to the same bits"
    );
    assert_eq!(strict, LOCKED, "the mode-machine golden moved: {strict:016x}");
}
