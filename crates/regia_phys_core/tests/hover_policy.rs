// SPDX-License-Identifier: MPL-2.0
//! Opt-in hover rules: game law tags, a ground type of the game's own, the seam driver over any
//! law, and the zero-sign, class-range and non-finite policies.

use regia_phys_core::Mode;
use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::hover::{
    AxisStep, HoverClass, HoverClassRange, HoverError, HoverInput, HoverIntegratorOn, HoverNonFinite,
    HoverParams, HoverPolicy, HoverRules, HoverSeamBody, HoverSeamDriver, HoverState, ZeroTie, axis_speed,
    step_hover, step_hover_on,
};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::seam::{ControllerDef, DefaultSeamHooks, Seam, SeamParams, StandIn};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter, restore, snapshot};
use regia_phys_core::types::{BasisPose, ColliderShape};
use regia_phys_core::world::WorldDef;

#[path = "support/hover_ground.rs"]
mod ground;

const LAW: HoverRules = HoverRules::Game(7);

/// A ground with no floor query at all: only its own method knows the height.
struct WaterLevel {
    level: f32,
}

impl WaterLevel {
    fn depth(&self, y: f32) -> f32 {
        self.level - y
    }
}

/// A two-field law of a game: it rises toward the water level at a fixed rate and drifts along Z.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Raft {
    position: Vec3,
    velocity: Vec3,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RaftParams {
    rise: f32,
    dt: f32,
}

impl StateHash for Raft {
    fn hash_into(&self, m: &mut Mix) {
        self.position.hash_into(m);
        self.velocity.hash_into(m);
    }
}
impl DetState for Raft {
    const STATE_TAG: [u8; 8] = *b"testraft";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        for v in self
            .position
            .to_array()
            .into_iter()
            .chain(self.velocity.to_array())
        {
            w.f32(v);
        }
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: Vec3::new(r.f32()?, r.f32()?, r.f32()?),
            velocity: Vec3::new(r.f32()?, r.f32()?, r.f32()?),
        })
    }
}
impl StateHash for RaftParams {
    fn hash_into(&self, m: &mut Mix) {
        self.rise.hash_into(m);
        self.dt.hash_into(m);
    }
}
impl DetState for RaftParams {
    const STATE_TAG: [u8; 8] = *b"raftparm";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.f32(self.rise);
        w.f32(self.dt);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            rise: r.f32()?,
            dt: r.f32()?,
        })
    }
}

impl HoverIntegratorOn<WaterLevel> for Raft {
    type Input = f32;
    type Params = RaftParams;
    type Report = f32;
    const RULES: HoverRules = LAW;
    fn step_mode(_: &RaftParams) -> Mode {
        Mode::Strict
    }
    fn integrate_on(&mut self, push: &f32, water: &WaterLevel, p: &RaftParams) -> Result<f32, HoverError> {
        let depth = water.depth(self.position.y);
        self.velocity.y = depth * p.rise;
        self.velocity.z += push * p.dt;
        self.position += self.velocity.scale(p.dt);
        Ok(depth)
    }
}
impl HoverSeamBody for Raft {
    fn seam_position(&self) -> Vec3 {
        self.position
    }
    fn seam_rotation(&self) -> Quaternion {
        Quaternion::IDENTITY
    }
    fn seam_velocity(&self) -> Vec3 {
        self.velocity
    }
    fn set_seam_position(&mut self, position: Vec3) {
        self.position = position;
    }
    fn set_seam_velocity(&mut self, velocity: Vec3) {
        self.velocity = velocity;
    }
}

const RAFT: Raft = Raft {
    position: Vec3::ZERO,
    velocity: Vec3::ZERO,
};
const RAFT_PARAMS: RaftParams = RaftParams { rise: 2.0, dt: 0.5 };

#[test]
fn a_game_law_steps_its_own_ground_type_under_its_own_tag() {
    let water = WaterLevel { level: 1.0 };
    let mut raft = RAFT;
    for wrong in [
        HoverRules::AxisSpringLaw,
        HoverRules::DetsimLaw,
        HoverRules::Game(8),
    ] {
        assert_eq!(
            step_hover_on(&mut raft, &4.0, &water, &RAFT_PARAMS, wrong),
            Err(HoverError::LawMismatch)
        );
        assert_eq!(raft, RAFT);
    }
    let depth = step_hover_on(&mut raft, &4.0, &water, &RAFT_PARAMS, LAW).expect("own law");
    assert_eq!(depth, 1.0);
    assert_eq!(raft.position, Vec3::new(0.0, 1.0, 1.0));
    assert_eq!(raft.velocity, Vec3::new(0.0, 2.0, 2.0));
}

#[test]
fn law_tags_round_trip_and_hash_apart() {
    let tags = [
        HoverRules::AxisSpringLaw,
        HoverRules::DetsimLaw,
        HoverRules::Game(0),
        HoverRules::Game(7),
        HoverRules::Game(u32::MAX),
    ];
    for (i, tag) in tags.iter().enumerate() {
        let bytes = snapshot(tag, 3).expect("a rule tag saves");
        let (_, back): (u64, HoverRules) = restore(&bytes).expect("a rule tag loads");
        assert_eq!(*tag, back);
        for other in &tags[i + 1..] {
            assert_ne!(tag.state_hash(), other.state_hash());
        }
    }
}

#[test]
fn step_hover_on_equals_step_hover_for_the_engine_law() {
    let g = ground::Rolling::default();
    let p = HoverParams::default();
    let input = HoverInput {
        throttle: 0.75,
        turn: -0.5,
        ..HoverInput::default()
    };
    let mut a = HoverState::new(HoverClass::default());
    a.pose.position = Vec3::new(3.0, 2.0, -1.0);
    let mut b = a;
    for _ in 0..90 {
        let ra = step_hover(&mut a, &input, &g, &p, HoverRules::AxisSpringLaw);
        let rb = step_hover_on(&mut b, &input, &g, &p, HoverRules::AxisSpringLaw);
        assert_eq!(ra, rb);
        assert_eq!(a.state_hash(), b.state_hash());
    }
}

#[test]
fn the_seam_driver_runs_any_law() {
    let id = EntityId {
        index: 1,
        generation: 1,
    };
    let mut seam = Seam::new(
        WorldDef {
            mode: Mode::Strict,
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        },
        SeamParams::default(),
    );
    seam.add_controller(&ControllerDef {
        entity: id,
        position: Vec3::ZERO,
        rotation: Quaternion::IDENTITY,
        velocity: Vec3::ZERO,
        shape: ColliderShape::Sphere { radius: 0.5 },
        mass: 10.0,
        stand_in: StandIn::Kinematic,
    })
    .expect("a sphere controller");
    let water = WaterLevel { level: 1.0 };
    let mut states = [(id, RAFT)];
    let inputs = [(id, 4.0f32)];
    {
        let mut driver = HoverSeamDriver::new(&mut states, &inputs, &water, &RAFT_PARAMS).with_rules(LAW);
        seam.step_with_driver(0.5, &NoStatics, &mut DefaultSeamHooks, &mut driver);
        assert_eq!(driver.outcomes(), &[(id, Ok(1.0))]);
    }
    assert_eq!(states[0].1.position, Vec3::new(0.0, 1.0, 1.0));

    let before = states;
    let mut driver = HoverSeamDriver::new(&mut states, &inputs, &water, &RAFT_PARAMS)
        .with_rules(HoverRules::AxisSpringLaw);
    seam.step_with_driver(0.5, &NoStatics, &mut DefaultSeamHooks, &mut driver);
    assert_eq!(driver.outcomes(), &[(id, Err(HoverError::LawMismatch))]);
    assert_eq!(states, before);
}

/// Settings whose forward drag cap ties `+0` against a `-0` speed.
fn tie(zero_tie: ZeroTie) -> HoverParams {
    HoverParams {
        universal_drag: 1.0,
        policy: HoverPolicy {
            zero_tie,
            ..HoverPolicy::default()
        },
        ..HoverParams::default()
    }
}

#[test]
fn the_drag_cap_keeps_the_selected_zero() {
    let class = HoverClass::default();
    let step = |speed, wanted| AxisStep {
        speed,
        wanted,
        limits: [4.0, 4.0],
        friction: 0.0,
        shed: 0.0,
        control: 0.0,
        strafe: false,
        drive: 1.0,
    };
    let bits = |zero_tie, speed, wanted| axis_speed(step(speed, wanted), &class, &tie(zero_tie)).to_bits();
    let (plus, minus) = (0.0f32.to_bits(), (-0.0f32).to_bits());
    // With no thrust the reverse push adds `-0`, so the step returns `-0 - cap`: `-0` for a `+0`
    // cap and `+0` for the speed's own `-0`.
    assert_eq!(bits(ZeroTie::Positive, -0.0, -1.0), minus);
    assert_eq!(bits(ZeroTie::SecondOperand, -0.0, -1.0), plus);
    // The two rules agree on every speed that is not a negative zero.
    for speed in [0.0, 1.0e-30, 0.5, 3.0, 40.0, -0.5, -40.0] {
        for wanted in [0.0, 1.0, -1.0, 4.0] {
            assert_eq!(
                bits(ZeroTie::Positive, speed, wanted),
                bits(ZeroTie::SecondOperand, speed, wanted),
                "speed {speed} wanted {wanted}"
            );
        }
    }
}

#[test]
fn signed_class_numbers_need_the_open_range() {
    let g = ground::Flat;
    let input = HoverInput {
        throttle: 1.0,
        manual: true,
        ..HoverInput::default()
    };
    let class = HoverClass {
        accel_thrust: -8.0,
        ..HoverClass::default()
    };
    let start = HoverState {
        pose: BasisPose {
            position: Vec3::new(0.0, class.altitude, 0.0),
            ..BasisPose::IDENTITY
        },
        ..HoverState::new(class)
    };
    let closed = HoverParams::default();
    let open = HoverParams {
        policy: HoverPolicy {
            class_range: HoverClassRange::AnyFinite,
            ..HoverPolicy::default()
        },
        ..closed
    };
    let mut state = start;
    assert_eq!(
        step_hover(&mut state, &input, &g, &closed, HoverRules::AxisSpringLaw),
        Err(HoverError::BadParams)
    );
    assert_eq!(state, start);
    step_hover(&mut state, &input, &g, &open, HoverRules::AxisSpringLaw).expect("open range");
    assert!(
        state.velocity.z < 0.0,
        "a negative thrust pushes backward: {:?}",
        state.velocity
    );

    // The override of the settings follows the same range.
    let overridden = |p: HoverParams| HoverParams {
        class_override: Some(class),
        ..p
    };
    assert!(!overridden(closed).is_valid());
    assert!(overridden(open).is_valid());

    // Zero altitude and non-finite numbers stay refused.
    for bad in [
        HoverClass {
            altitude: 0.0,
            ..class
        },
        HoverClass {
            accel_thrust: f32::NAN,
            ..class
        },
        HoverClass {
            veloc_forward: f32::NEG_INFINITY,
            ..class
        },
    ] {
        let mut state = HoverState { params: bad, ..start };
        assert_eq!(
            step_hover(&mut state, &input, &g, &open, HoverRules::AxisSpringLaw),
            Err(HoverError::BadParams)
        );
    }
}

#[test]
fn pass_through_leaves_non_finite_rates_and_poses() {
    let g = ground::Flat;
    let recover = HoverParams::default();
    let pass = HoverParams {
        policy: HoverPolicy {
            non_finite: HoverNonFinite::PassThrough,
            ..HoverPolicy::default()
        },
        ..recover
    };
    let mut start = HoverState::new(HoverClass::default());
    start.pose.position.y = 1.0;
    start.pitch_rate = f32::INFINITY;
    let step = |p: &HoverParams, mut s: HoverState| {
        let out = step_hover(&mut s, &HoverInput::default(), &g, p, HoverRules::AxisSpringLaw)
            .expect("valid settings");
        (s, out)
    };
    let (kept, out) = step(&recover, start);
    assert!(out.non_finite && kept.pitch_rate.is_finite() && kept.pitch.is_finite());
    let (passed, out) = step(&pass, start);
    assert!(out.non_finite && !(passed.pitch_rate.is_finite() && passed.pitch.is_finite()));

    // A non-finite position never steps, under either rule.
    start.pitch_rate = 0.0;
    start.pose.position.x = f32::NAN;
    start.velocity = Vec3::X;
    for p in [&recover, &pass] {
        let (state, out) = step(p, start);
        assert!(out.non_finite);
        assert_eq!(state.velocity, Vec3::X);
    }

    // Finite states take the same path under both rules.
    let mut a = HoverState::new(HoverClass::default());
    a.pose.position.y = 2.0;
    let mut b = a;
    for _ in 0..60 {
        a = step(&recover, a).0;
        b = step(&pass, b).0;
        assert_eq!(a.state_hash(), b.state_hash());
    }
}

#[test]
fn a_policy_survives_a_snapshot_and_moves_the_hash() {
    let base = HoverParams::default();
    let policies = [
        HoverPolicy {
            zero_tie: ZeroTie::SecondOperand,
            ..HoverPolicy::default()
        },
        HoverPolicy {
            class_range: HoverClassRange::AnyFinite,
            ..HoverPolicy::default()
        },
        HoverPolicy {
            non_finite: HoverNonFinite::PassThrough,
            ..HoverPolicy::default()
        },
    ];
    for policy in policies {
        for mode in [Mode::Strict, Mode::Fast] {
            let p = HoverParams { mode, policy, ..base };
            let bytes = snapshot(&p, 1).expect("settings save");
            let (_, back): (u64, HoverParams) = restore(&bytes).expect("settings load");
            assert_eq!(p, back);
            assert_ne!(p.state_hash(), HoverParams { mode, ..base }.state_hash());
        }
    }
}
