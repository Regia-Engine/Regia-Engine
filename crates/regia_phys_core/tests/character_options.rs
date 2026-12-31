// SPDX-License-Identifier: MPL-2.0
//! One contract per opt-in rule of the character family, plus a locked scenario with all of them on.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::character::StepTick;
use regia_phys_core::character::walker::{
    AccelerationRule, CommandFrame, ConditionRule, ContactRule, ControlKick, ControlParams, FallDragRule,
    GravityRule, JumpRule, NonFiniteVelocityRule, RotationRule, SlopeCommand, TerrainLimits, TiltParams,
    TurnParams, VelocityRule, WalkerAttitude, WalkerError, WalkerInput, WalkerOptions, WalkerParams,
    WalkerReport, WalkerState, step,
};
use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{DetMath, Mode, PinnedLibm, StateHash};
use rng::Rng;

const DT: f32 = 0.25;

/// A plane rising along X with an optional ledge of height `ledge.1` from `x >= ledge.0`.
#[derive(Clone, Copy, Default)]
struct Ground {
    slope: f32,
    ledge: Option<(f32, f32)>,
}
impl Ground {
    fn normal(&self) -> Vec3 {
        Vec3::new(-self.slope, 1.0, 0.0).normalize()
    }
}
impl FloorQuery for Ground {
    fn floor_under(&self, xz: [f32; 2], _: f32) -> Option<FloorSample> {
        let ledge = self.ledge.filter(|l| xz[0] >= l.0).map_or(0.0, |l| l.1);
        Some(FloorSample {
            y: self.slope * xz[0] + ledge,
            normal: self.normal().to_array(),
            kind: FloorKind::Surface,
            layer: 0,
            hit_id: FloorHitId::Triangle(0),
            rule: FloorRule::SurfaceInReach,
        })
    }
    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.floor_under(xz, 0.0)
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, _: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }
    fn ceiling_over(&self, _: [f32; 2], _: f32) -> Option<f32> {
        None
    }
    fn layer_of_point(&self, _: [f32; 3]) -> u32 {
        0
    }
}
const FLAT: Ground = Ground {
    slope: 0.0,
    ledge: None,
};
/// Unit normal `(-0.6, 0.8, 0)`.
const RAMP: Ground = Ground {
    slope: 0.75,
    ledge: None,
};

fn with(options: WalkerOptions) -> WalkerParams {
    WalkerParams {
        max_speed: 8.0,
        acceleration: 8.0,
        braking: 8.0,
        gravity: 8.0,
        jump_speed: 4.0,
        step_up: 4.0,
        snap_down: 4.0,
        options,
        ..WalkerParams::default()
    }
}
fn still(options: WalkerOptions) -> WalkerParams {
    WalkerParams {
        max_speed: 0.0,
        acceleration: 0.0,
        braking: 0.0,
        gravity: 0.0,
        ..with(options)
    }
}
fn resting() -> WalkerState {
    WalkerState {
        grounded: true,
        ..WalkerState::default()
    }
}
fn airborne(velocity: Vec3) -> WalkerState {
    WalkerState {
        position: Vec3::new(0.0, 64.0, 0.0),
        velocity,
        ..WalkerState::default()
    }
}
fn walk(x: f32, z: f32) -> WalkerInput {
    WalkerInput {
        movement: [x, z],
        ..WalkerInput::default()
    }
}
fn jump() -> WalkerInput {
    WalkerInput {
        jump: true,
        ..WalkerInput::default()
    }
}
fn tick(dt: f32, mode: Mode) -> StepTick<'static> {
    StepTick {
        dt,
        mode,
        math: &PinnedLibm,
    }
}
fn run(
    p: &WalkerParams,
    ground: Ground,
    start: WalkerState,
    input: &WalkerInput,
) -> (WalkerState, WalkerReport) {
    let mut s = start;
    let report = step(p, &ground, &mut s, input, tick(DT, Mode::Strict)).expect("valid test fixture");
    (s, report)
}
#[track_caller]
fn near(a: Vec3, b: Vec3) {
    assert!((a - b).length() < 1.0e-4, "{a:?} is not {b:?}");
}

#[test]
fn gravity_on_the_floor_is_removed_by_the_contact_and_kicks_again_after_it() {
    let idle = WalkerInput::default();
    let (s, _) = run(&with(WalkerOptions::default()), FLAT, resting(), &idle);
    assert_eq!(s.velocity.y, 0.0);
    for contact in [ContactRule::Level, ContactRule::Normal { rest_speed: 0.125 }] {
        let p = with(WalkerOptions {
            gravity: GravityRule::Always,
            contact,
            ..WalkerOptions::default()
        });
        let mut s = resting();
        for _ in 0..4 {
            s = run(&p, FLAT, s, &idle).0;
            assert!(s.grounded);
            assert_eq!(s.position, Vec3::ZERO);
            assert_eq!(s.velocity, Vec3::new(0.0, -1.0, 0.0), "gravity over half a tick");
        }
    }
}

fn three_speeds() -> ControlParams {
    ControlParams {
        forward_speed: 8.0,
        reverse_speed: 3.0,
        lateral_speed: 5.0,
        ..ControlParams::default()
    }
}

#[test]
fn body_commands_use_forward_reverse_and_lateral_speeds_along_the_body_axes() {
    let options = WalkerOptions {
        command: CommandFrame::Body,
        ground: Some(three_speeds()),
        ..WalkerOptions::default()
    };
    let p = WalkerParams {
        velocity_rule: VelocityRule::Desired,
        ..with(options)
    };
    for (command, expected) in [
        ([0.0, 1.0], [0.0, 8.0]),
        ([0.0, -1.0], [0.0, -3.0]),
        ([1.0, 0.0], [5.0, 0.0]),
        ([-1.0, 0.0], [-5.0, 0.0]),
        ([0.5, -0.5], [2.5, -1.5]),
    ] {
        let (s, _) = run(&p, FLAT, resting(), &walk(command[0], command[1]));
        assert_eq!([s.velocity.x, s.velocity.z], expected, "{command:?}");
        let turned = WalkerState {
            yaw: core::f32::consts::FRAC_PI_2,
            ..resting()
        };
        let (s, _) = run(&p, FLAT, turned, &walk(command[0], command[1]));
        near(s.velocity, Vec3::new(expected[1], 0.0, -expected[0]));
    }
    // The world frame reads the forward speed alone, whatever the yaw.
    let world = WalkerParams {
        options: WalkerOptions {
            command: CommandFrame::World,
            ..options
        },
        ..p
    };
    let (s, _) = run(&world, FLAT, resting(), &walk(-1.0, 0.0));
    assert_eq!(s.velocity, Vec3::new(-8.0, 0.0, 0.0));
}

#[test]
fn a_projected_command_follows_the_slope_and_keeps_the_shortened_length() {
    let options = WalkerOptions {
        slope_command: SlopeCommand::Project,
        acceleration: AccelerationRule::InverseStep,
        contact: ContactRule::Normal { rest_speed: 0.125 },
        ..WalkerOptions::default()
    };
    let p = WalkerParams {
        velocity_rule: VelocityRule::Desired,
        ..with(options)
    };
    let (s, _) = run(&p, RAMP, resting(), &walk(1.0, 0.0));
    near(s.velocity, Vec3::new(5.12, 3.84, 0.0));
    assert!((s.velocity.length() - 6.4).abs() < 1.0e-4, "8 m/s times normal.y");
    near(s.position, Vec3::new(1.28, 0.96, 0.0));
    assert!(s.grounded);
    let flat_command = WalkerParams {
        options: WalkerOptions {
            slope_command: SlopeCommand::Horizontal,
            ..options
        },
        ..p
    };
    let (s, _) = run(&flat_command, RAMP, resting(), &walk(1.0, 0.0));
    near(s.position, Vec3::new(2.0, 1.5, 0.0));
}

#[test]
fn the_inverse_step_rule_limits_the_three_dimensional_acceleration() {
    let options = WalkerOptions {
        slope_command: SlopeCommand::Project,
        acceleration: AccelerationRule::InverseStep,
        contact: ContactRule::Normal { rest_speed: 0.125 },
        ..WalkerOptions::default()
    };
    // 8 m/s^2 for a quarter second along the surface.
    let (s, _) = run(&with(options), RAMP, resting(), &walk(1.0, 0.0));
    near(s.velocity, Vec3::new(1.6, 1.2, 0.0));
    // The horizontal rule spends the whole limit on X.
    let horizontal = WalkerOptions {
        acceleration: AccelerationRule::VelocityChange,
        ..options
    };
    let (s, _) = run(&with(horizontal), RAMP, resting(), &walk(1.0, 0.0));
    near(s.position, Vec3::new(0.5, 0.375, 0.0));
    // Without support the control has no vertical part.
    let (s, _) = run(
        &with(options),
        FLAT,
        airborne(Vec3::new(0.0, -6.0, 0.0)),
        &walk(1.0, 0.0),
    );
    assert_eq!(s.velocity, Vec3::new(2.0, -8.0, 0.0));
    // A zero limit gives no control, and a limit of `PerAxis` applies to each axis.
    let mut p = with(options);
    p.acceleration = 0.0;
    let (s, _) = run(&p, FLAT, airborne(Vec3::new(1.0e-30, 1.0, 0.0)), &walk(1.0, 0.0));
    assert_eq!(s.velocity.x, 1.0e-30);
    let mut p = with(options);
    p.velocity_rule = VelocityRule::PerAxis;
    let (s, _) = run(&p, FLAT, resting(), &walk(0.75, 0.5));
    assert_eq!(s.velocity, Vec3::new(2.0, 0.0, 2.0));
}

#[test]
fn a_split_control_kick_moves_only_half_of_the_change_before_the_drift() {
    for acceleration in [AccelerationRule::VelocityChange, AccelerationRule::InverseStep] {
        let base = WalkerOptions {
            acceleration,
            ..WalkerOptions::default()
        };
        let (s, _) = run(&with(base), FLAT, resting(), &walk(1.0, 0.0));
        assert_eq!((s.velocity.x, s.position.x), (2.0, 0.5));
        let split = WalkerOptions {
            control_kick: ControlKick::Split,
            ..base
        };
        let (s, _) = run(&with(split), FLAT, resting(), &walk(1.0, 0.0));
        assert_eq!((s.velocity.x, s.position.x), (2.0, 0.25));
    }
}

#[test]
fn rising_and_falling_select_their_own_control_settings() {
    let set = |acceleration| {
        Some(ControlParams {
            forward_speed: 8.0,
            acceleration,
            ..ControlParams::default()
        })
    };
    let p = WalkerParams {
        air_control: 0.0,
        ..with(WalkerOptions {
            rising: set(2.0),
            falling: set(4.0),
            ..WalkerOptions::default()
        })
    };
    let speed = |vy: f32| {
        run(&p, FLAT, airborne(Vec3::new(0.0, vy, 0.0)), &walk(1.0, 0.0))
            .0
            .velocity
            .x
    };
    assert_eq!(speed(4.0), 0.5);
    assert_eq!(speed(0.0), 0.5, "zero vertical speed counts as rising");
    assert_eq!(speed(-4.0), 1.0);
    let (s, _) = run(&p, FLAT, resting(), &walk(1.0, 0.0));
    assert_eq!(s.velocity.x, 2.0, "the ground keeps the parent settings");
    let shared = WalkerParams {
        air_control: 0.5,
        ..with(WalkerOptions::default())
    };
    let (s, _) = run(&shared, FLAT, airborne(Vec3::ZERO), &walk(1.0, 0.0));
    assert_eq!(s.velocity.x, 1.0, "without a set the air control factor applies");
}

#[test]
fn an_impulse_jump_adds_velocity_along_the_weighted_direction_over_both_kicks() {
    let rule = |normal_weight, up_weight| WalkerOptions {
        jump: JumpRule::Impulse {
            normal_weight,
            up_weight,
        },
        ..WalkerOptions::default()
    };
    let (s, report) = run(&still(rule(1.0, 2.0)), FLAT, resting(), &jump());
    assert!(report.jumped && !s.grounded);
    assert_eq!((s.velocity.y, s.position.y), (4.0, 0.5));
    let (s, _) = run(&still(WalkerOptions::default()), FLAT, resting(), &jump());
    assert_eq!(
        (s.velocity.y, s.position.y),
        (4.0, 1.0),
        "the default sets it before the drift"
    );
    let moving = WalkerState {
        velocity: Vec3::new(1.0, 0.0, 0.0),
        ..resting()
    };
    for (weights, expected) in [
        ((1.0, 0.0), Vec3::new(-2.4, 3.2, 0.0)),
        ((0.0, 1.0), Vec3::new(0.0, 4.0, 0.0)),
        ((1.0, 1.0), Vec3::new(-0.6, 1.8, 0.0).normalize().scale(4.0)),
    ] {
        let (s, _) = run(&still(rule(weights.0, weights.1)), RAMP, moving, &jump());
        near(s.velocity, expected + moving.velocity);
    }
}

#[test]
fn quadratic_fall_drag_acts_only_while_falling() {
    let rule = |fall_drag| {
        still(WalkerOptions {
            fall_drag,
            ..WalkerOptions::default()
        })
    };
    let idle = WalkerInput::default();
    let vertical = rule(FallDragRule::Vertical { coefficient: 0.125 });
    let body_up = rule(FallDragRule::BodyUp { coefficient: 0.125 });
    let fall = airborne(Vec3::new(3.0, -4.0, 0.0));
    // (0.125*4)*4 = 2 m/s^2, and (0.125*5)*4 = 2.5 m/s^2 with the total speed.
    assert_eq!(
        run(&vertical, FLAT, fall, &idle).0.velocity,
        Vec3::new(3.0, -3.5, 0.0)
    );
    assert_eq!(
        run(&body_up, FLAT, fall, &idle).0.velocity,
        Vec3::new(3.0, -3.375, 0.0)
    );
    let rise = airborne(Vec3::new(3.0, 4.0, 0.0));
    for p in [&vertical, &body_up] {
        assert_eq!(run(p, FLAT, rise, &idle).0.velocity, rise.velocity);
    }
    // A tilted body pushes along its own up axis: speed 4, 3.2 m/s of it against `up`.
    let mut p = body_up;
    p.options.rotation = RotationRule::Attitude {
        max_rate: 8.0,
        tilt_up_weight: 1.0,
    };
    let tilted = WalkerState {
        attitude: Some(WalkerAttitude {
            right: Vec3::new(0.8, -0.6, 0.0),
            up: Vec3::new(0.6, 0.8, 0.0),
            ..WalkerAttitude::level(0.0, &PinnedLibm)
        }),
        ..airborne(Vec3::new(0.0, -4.0, 0.0))
    };
    let (s, _) = run(&p, FLAT, tilted, &idle);
    near(s.velocity, Vec3::new(0.24, -3.68, 0.0));
}

#[test]
fn a_normal_contact_keeps_the_sliding_velocity_and_rests_below_the_threshold() {
    let rule = |rest_speed| {
        still(WalkerOptions {
            contact: ContactRule::Normal { rest_speed },
            ..WalkerOptions::default()
        })
    };
    let idle = WalkerInput::default();
    let fall = WalkerState {
        position: Vec3::new(0.0, 0.5, 0.0),
        velocity: Vec3::new(0.0, -5.0, 0.0),
        ..WalkerState::default()
    };
    let (s, report) = run(&rule(0.125), RAMP, fall, &idle);
    near(s.velocity, Vec3::new(-2.4, -1.8, 0.0));
    let impact = report.landing.expect("the character lands");
    assert!((impact.speed - 4.0).abs() < 1.0e-4);
    assert!(s.grounded && s.position.y == 0.0);
    let (s, _) = run(&still(WalkerOptions::default()), RAMP, fall, &idle);
    assert_eq!(s.velocity, Vec3::ZERO, "the level contact removes the slide");
    // Moving out of the floor from below it: the threshold decides, the velocity stays.
    let rise = WalkerState {
        position: Vec3::new(0.0, -0.25, 0.0),
        velocity: Vec3::new(0.0, 0.5, 0.0),
        ..WalkerState::default()
    };
    for (threshold, rests) in [(0.75, true), (0.5, false), (0.25, false)] {
        let (s, report) = run(&rule(threshold), FLAT, rise, &idle);
        assert_eq!(s.grounded, rests, "{threshold}");
        assert_eq!((s.position.y, s.velocity.y), (0.0, 0.5));
        assert!(report.landing.is_none());
    }
}

fn steering(turn: TurnParams, tilt: TiltParams, max_rate: f32) -> WalkerParams {
    let set = Some(ControlParams {
        turn,
        tilt,
        ..ControlParams::default()
    });
    still(WalkerOptions {
        ground: set,
        rising: set,
        falling: set,
        rotation: RotationRule::Attitude {
            max_rate,
            tilt_up_weight: 2.0,
        },
        ..WalkerOptions::default()
    })
}
fn body(s: &WalkerState) -> WalkerAttitude {
    s.attitude.expect("the attitude rule stores an orientation")
}

#[test]
fn yaw_steering_accelerates_toward_a_limit_blended_by_the_command() {
    let turn = TurnParams {
        gain: 2.0,
        idle_rate: 1.0,
        moving_rate: 3.0,
    };
    let p = steering(turn, TiltParams::default(), 8.0);
    let steer = |movement, turn| WalkerInput {
        movement,
        turn,
        ..WalkerInput::default()
    };
    let (s, _) = run(&p, FLAT, resting(), &steer([0.0; 2], 1.0));
    assert_eq!(body(&s).yaw_rate, 0.5, "gain times a quarter second");
    assert!((s.yaw - 0.125).abs() < 1.0e-6);
    let (sin, cos) = (DetMath::sin(&PinnedLibm, s.yaw), DetMath::cos(&PinnedLibm, s.yaw));
    near(body(&s).front, Vec3::new(sin, 0.0, cos));
    for (movement, limit) in [([0.0; 2], 1.0), ([0.0, 1.0], 3.0), ([0.0, 0.5], 1.5)] {
        let mut s = resting();
        for _ in 0..64 {
            s = run(&p, FLAT, s, &steer(movement, 1.0)).0;
        }
        assert!(
            (body(&s).yaw_rate - limit).abs() < 1.0e-3,
            "{movement:?}: {}",
            body(&s).yaw_rate
        );
    }
    let slow = steering(turn, TiltParams::default(), 0.25);
    let (s, _) = run(&slow, FLAT, resting(), &steer([0.0; 2], 1.0));
    assert_eq!(body(&s).yaw_rate, 0.25, "the rate cap");
    // A zero limit brakes at full gain instead of dividing by zero.
    let stopped = steering(
        TurnParams {
            gain: 2.0,
            ..TurnParams::default()
        },
        TiltParams::default(),
        8.0,
    );
    let (s, _) = run(&stopped, FLAT, s, &steer([0.0; 2], 1.0));
    assert_eq!(body(&s).yaw_rate, -0.25);
    // The default rule keeps an angle, ignores the steering command and drops the orientation.
    let mut command = steer([0.0; 2], 1.0);
    command.yaw_rate = 2.0;
    let (s, _) = run(
        &still(WalkerOptions::default()),
        FLAT,
        WalkerState { yaw: 1.0, ..s },
        &command,
    );
    assert_eq!((s.yaw, s.attitude), (1.5, None));
}

#[test]
fn pitch_and_roll_track_the_slope_and_the_command_leans() {
    let tilt = TiltParams {
        damping: 4.0,
        tracking: 8.0,
        pitch_aim: 0.5,
        pitch_forward: 0.25,
        roll_lateral: 0.125,
    };
    let p = steering(TurnParams::default(), tilt, 8.0);
    let settle = |ground: Ground, start: WalkerState, input: WalkerInput| {
        let mut s = start;
        for _ in 0..512 {
            step(&p, &ground, &mut s, &input, tick(0.0625, Mode::Strict)).expect("valid test fixture");
            let a = body(&s);
            for (x, y) in [(a.right, a.up), (a.up, a.front), (a.front, a.right)] {
                assert!(x.dot(y).abs() < 1.0e-5 && (x.length() - 1.0).abs() < 1.0e-5);
            }
        }
        s
    };
    let up = settle(RAMP, resting(), WalkerInput::default());
    near(body(&up).up, (RAMP.normal() + Vec3::Y.scale(2.0)).normalize());
    // Without support the body returns upright.
    let mut fly = airborne(Vec3::ZERO);
    fly.attitude = up.attitude;
    near(body(&settle(FLAT, fly, WalkerInput::default())).up, Vec3::Y);
    let aim = WalkerInput {
        aim: 1.0,
        ..WalkerInput::default()
    };
    for (input, front_y, right_y) in [
        (aim, 0.5, 0.0),
        (walk(0.0, 1.0), -0.25, 0.0),
        (walk(1.0, 0.0), 0.0, -0.125),
    ] {
        let a = body(&settle(FLAT, resting(), input));
        assert!((a.front.y - front_y).abs() < 1.0e-3, "{input:?} {a:?}");
        assert!((a.right.y - right_y).abs() < 1.0e-3, "{input:?} {a:?}");
    }
    // Zero tracking and damping leave the rates alone.
    let free = steering(TurnParams::default(), TiltParams::default(), 8.0);
    let mut s = resting();
    s.attitude = Some(WalkerAttitude {
        pitch_rate: 0.5,
        roll_rate: -0.5,
        ..WalkerAttitude::level(0.0, &PinnedLibm)
    });
    let (s, _) = run(&free, FLAT, s, &aim);
    assert_eq!((body(&s).pitch_rate, body(&s).roll_rate), (0.5, -0.5));
}

#[test]
fn an_unusable_orientation_is_refused_without_changing_the_state() {
    let p = steering(TurnParams::default(), TiltParams::default(), 8.0);
    let level = WalkerAttitude::level(0.0, &PinnedLibm);
    for attitude in [
        WalkerAttitude {
            front: Vec3::ZERO,
            ..level
        },
        WalkerAttitude {
            up: level.front,
            ..level
        },
        WalkerAttitude {
            yaw_rate: f32::INFINITY,
            ..level
        },
    ] {
        let mut s = resting();
        s.attitude = Some(attitude);
        let before = s;
        let result = step(&p, &FLAT, &mut s, &WalkerInput::default(), tick(DT, Mode::Strict));
        assert_eq!(result, Err(WalkerError::BadState));
        assert_eq!(s, before);
    }
}

#[test]
fn each_terrain_limit_switches_off_alone() {
    let p = |terrain| WalkerParams {
        velocity_rule: VelocityRule::Desired,
        step_up: 0.5,
        snap_down: 0.5,
        ..with(WalkerOptions {
            terrain,
            ..WalkerOptions::default()
        })
    };
    let none = TerrainLimits::default();
    let east = walk(1.0, 0.0);
    let steep = Ground {
        slope: 2.0,
        ledge: None,
    };
    let any_slope = TerrainLimits {
        any_slope: true,
        ..none
    };
    let idle = WalkerInput::default();
    assert!(!run(&p(none), steep, resting(), &idle).0.grounded);
    assert!(run(&p(any_slope), steep, resting(), &idle).0.grounded);
    let wall = Ground {
        slope: 0.0,
        ledge: Some((1.0, 3.0)),
    };
    let any_step = TerrainLimits {
        any_step: true,
        ..none
    };
    let (s, report) = run(&p(none), wall, resting(), &east);
    assert!(report.blocked && s.position == Vec3::ZERO);
    let (s, report) = run(&p(any_step), wall, resting(), &east);
    assert!(!report.blocked && s.grounded);
    assert_eq!(s.position, Vec3::new(2.0, 3.0, 0.0));
    let drop = Ground {
        slope: 0.0,
        ledge: Some((1.0, -3.0)),
    };
    let any_snap = TerrainLimits {
        any_snap: true,
        ..none
    };
    let (s, _) = run(&p(none), drop, resting(), &east);
    assert!(!s.grounded && s.position.y == 0.0);
    let (s, _) = run(&p(any_snap), drop, resting(), &east);
    assert!(s.grounded && s.position.y == -3.0);
}

#[test]
fn the_condition_factor_scales_control_but_not_body_size() {
    let p = with(WalkerOptions::default());
    let at = |condition, jump| WalkerInput {
        condition,
        jump,
        size: 2.0,
        ..walk(1.0, 0.0)
    };
    let (s, _) = run(&p, FLAT, resting(), &at(0.5, false));
    assert_eq!(s.velocity.x, 1.0, "half the acceleration");
    let quick = WalkerParams {
        velocity_rule: VelocityRule::Desired,
        ..p
    };
    assert_eq!(run(&quick, FLAT, resting(), &at(0.5, false)).0.velocity.x, 4.0);
    let (s, report) = run(&p, FLAT, resting(), &at(0.5, true));
    assert!(report.jumped);
    assert_eq!(
        s.velocity.y, 0.0,
        "a 2 m/s jump against 8 m/s^2 for a quarter second"
    );
    // Zero stops all control: the character coasts and cannot jump.
    let coast = WalkerState {
        velocity: Vec3::new(3.0, 0.0, 0.0),
        ..resting()
    };
    let (s, report) = run(&p, FLAT, coast, &at(0.0, true));
    assert_eq!(s.velocity, coast.velocity);
    assert!(!report.jumped && s.grounded);
    // Every scaled field takes the factor once, and the lean gains none.
    let set = ControlParams {
        forward_speed: 1.0,
        reverse_speed: 2.0,
        lateral_speed: 3.0,
        acceleration: 4.0,
        braking: 5.0,
        turn: TurnParams {
            gain: 6.0,
            idle_rate: 7.0,
            moving_rate: 8.0,
        },
        tilt: TiltParams {
            damping: 9.0,
            tracking: 10.0,
            pitch_aim: 11.0,
            pitch_forward: 12.0,
            roll_lateral: 13.0,
        },
    };
    let half = set.scaled(0.5);
    assert_eq!(
        half,
        ControlParams {
            forward_speed: 0.5,
            reverse_speed: 1.0,
            lateral_speed: 1.5,
            acceleration: 2.0,
            braking: 2.5,
            turn: TurnParams {
                gain: 3.0,
                idle_rate: 3.5,
                moving_rate: 4.0,
            },
            tilt: TiltParams {
                damping: 4.5,
                tracking: 5.0,
                ..set.tilt
            },
        }
    );
}

#[test]
fn a_clamped_condition_inside_the_interval_is_used_bit_for_bit() {
    let clamp = WalkerOptions {
        condition: ConditionRule::Clamp { non_finite: 0.75 },
        ..WalkerOptions::default()
    };
    for raw in [0.0, -0.0, f32::from_bits(1), 0.5, 1.0_f32.next_down(), 1.0] {
        let factor = clamp.condition_factor(raw).map(f32::to_bits);
        assert_eq!(factor, Some(raw.to_bits()), "{raw:?}");
    }
    for (raw, end) in [(-f32::from_bits(1), 0.0_f32), (1.0_f32.next_up(), 1.0)] {
        let factor = clamp.condition_factor(raw).map(f32::to_bits);
        assert_eq!(factor, Some(end.to_bits()), "{raw:?}");
    }
}

#[test]
fn the_condition_rule_refuses_or_clamps() {
    let refuse = WalkerOptions::default();
    let clamp = WalkerOptions {
        condition: ConditionRule::Clamp { non_finite: 0.75 },
        ..refuse
    };
    for (raw, plain, clamped) in [
        (0.5, Some(0.5), 0.5),
        (2.0, Some(2.0), 1.0),
        (-1.0, None, 0.0),
        (f32::NAN, None, 0.75),
        (f32::INFINITY, None, 0.75),
    ] {
        assert_eq!(refuse.condition_factor(raw), plain, "{raw}");
        assert_eq!(clamp.condition_factor(raw), Some(clamped), "{raw}");
        let input = WalkerInput {
            condition: raw,
            ..walk(1.0, 0.0)
        };
        let mut s = resting();
        let result = step(&with(refuse), &FLAT, &mut s, &input, tick(DT, Mode::Strict));
        if plain.is_none() {
            assert_eq!(result, Err(WalkerError::BadInput), "{raw}");
            assert_eq!(s, resting());
        } else {
            assert!(result.is_ok());
        }
        let (s, _) = run(&with(clamp), FLAT, resting(), &input);
        assert_eq!(s.velocity.x, 2.0 * clamped, "{raw}");
    }
}

#[test]
fn a_non_finite_velocity_is_refused_or_replaced_by_zero() {
    let refuse = with(WalkerOptions::default());
    let zero = with(WalkerOptions {
        non_finite_velocity: NonFiniteVelocityRule::Zero,
        ..WalkerOptions::default()
    });
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let start = airborne(Vec3::new(bad, 1.0, 2.0));
        let mut s = start;
        let idle = WalkerInput::default();
        assert_eq!(
            step(&refuse, &FLAT, &mut s, &idle, tick(DT, Mode::Strict)),
            Err(WalkerError::BadState)
        );
        assert_eq!(s.position, start.position);
        let (s, _) = run(&zero, FLAT, start, &idle);
        assert_eq!(
            s.velocity,
            Vec3::new(0.0, -2.0, 0.0),
            "all three axes restart at zero"
        );
        let mut lost = airborne(Vec3::ZERO);
        lost.position.x = bad;
        assert_eq!(
            step(&zero, &FLAT, &mut lost, &idle, tick(DT, Mode::Strict)),
            Err(WalkerError::BadState)
        );
    }
}

/// Every option away from its default at once.
fn everything() -> WalkerOptions {
    let set = |scale: f32| {
        Some(
            ControlParams {
                forward_speed: 6.0,
                reverse_speed: 3.0,
                lateral_speed: 4.0,
                acceleration: 16.0,
                braking: 24.0,
                turn: TurnParams {
                    gain: 12.0,
                    idle_rate: 3.0,
                    moving_rate: 1.5,
                },
                tilt: TiltParams {
                    damping: 6.0,
                    tracking: 20.0,
                    pitch_aim: 0.5,
                    pitch_forward: 0.25,
                    roll_lateral: 0.125,
                },
            }
            .scaled(scale),
        )
    };
    WalkerOptions {
        gravity: GravityRule::Always,
        command: CommandFrame::Body,
        slope_command: SlopeCommand::Project,
        acceleration: AccelerationRule::InverseStep,
        control_kick: ControlKick::Split,
        ground: set(1.0),
        rising: set(0.25),
        falling: set(0.5),
        jump: JumpRule::Impulse {
            normal_weight: 1.0,
            up_weight: 3.0,
        },
        fall_drag: FallDragRule::BodyUp { coefficient: 0.0625 },
        contact: ContactRule::Normal { rest_speed: 0.0625 },
        terrain: TerrainLimits {
            any_slope: true,
            any_step: true,
            any_snap: false,
        },
        rotation: RotationRule::Attitude {
            max_rate: 6.0,
            tilt_up_weight: 1.5,
        },
        condition: ConditionRule::Clamp { non_finite: 0.5 },
        non_finite_velocity: NonFiniteVelocityRule::Zero,
    }
}

#[test]
fn every_option_and_steering_input_changes_the_hash_and_survives_a_snapshot() {
    let all = everything();
    let base = WalkerOptions::default();
    let single = [
        WalkerOptions {
            gravity: all.gravity,
            ..base
        },
        WalkerOptions {
            command: all.command,
            ..base
        },
        WalkerOptions {
            slope_command: all.slope_command,
            ..base
        },
        WalkerOptions {
            acceleration: all.acceleration,
            ..base
        },
        WalkerOptions {
            control_kick: all.control_kick,
            ..base
        },
        WalkerOptions {
            ground: all.ground,
            ..base
        },
        WalkerOptions {
            rising: all.rising,
            ..base
        },
        WalkerOptions {
            falling: all.falling,
            ..base
        },
        WalkerOptions {
            jump: all.jump,
            ..base
        },
        WalkerOptions {
            fall_drag: all.fall_drag,
            ..base
        },
        WalkerOptions {
            contact: all.contact,
            ..base
        },
        WalkerOptions {
            terrain: all.terrain,
            ..base
        },
        WalkerOptions {
            rotation: all.rotation,
            ..base
        },
        WalkerOptions {
            condition: all.condition,
            ..base
        },
        WalkerOptions {
            non_finite_velocity: all.non_finite_velocity,
            ..base
        },
        all,
    ];
    let mut hashes = vec![with(base).state_hash()];
    for options in single {
        let p = with(options);
        let data = snapshot(&p, 3).expect("valid test fixture");
        let (_, back): (u64, WalkerParams) = restore(&data).expect("valid test fixture");
        assert_eq!(back, p);
        assert_eq!(back.state_hash(), p.state_hash());
        hashes.push(p.state_hash());
    }
    let idle = WalkerInput::default();
    let inputs = [
        idle,
        WalkerInput {
            condition: 0.5,
            ..idle
        },
        WalkerInput { turn: 0.5, ..idle },
        WalkerInput { aim: 0.5, ..idle },
    ];
    for input in inputs {
        let data = snapshot(&input, 3).expect("valid test fixture");
        let (_, back): (u64, WalkerInput) = restore(&data).expect("valid test fixture");
        assert_eq!(back, input);
        hashes.push(input.state_hash());
    }
    let level = WalkerAttitude::level(0.0, &PinnedLibm);
    let x = Vec3::new(1.0, 0.0, 0.0);
    let attitudes = [
        level,
        WalkerAttitude {
            right: level.right + x,
            ..level
        },
        WalkerAttitude {
            up: level.up + x,
            ..level
        },
        WalkerAttitude {
            front: level.front + x,
            ..level
        },
        WalkerAttitude {
            yaw_rate: 1.0,
            ..level
        },
        WalkerAttitude {
            pitch_rate: 1.0,
            ..level
        },
        WalkerAttitude {
            roll_rate: 1.0,
            ..level
        },
    ];
    hashes.push(resting().state_hash());
    for attitude in attitudes {
        let mut s = resting();
        s.attitude = Some(attitude);
        let data = snapshot(&s, 3).expect("valid test fixture");
        let (_, back): (u64, WalkerState) = restore(&data).expect("valid test fixture");
        assert_eq!(back, s);
        hashes.push(s.state_hash());
    }
    let count = hashes.len();
    hashes.sort_unstable();
    hashes.dedup();
    assert_eq!(hashes.len(), count);
}

#[test]
fn option_domains_are_checked() {
    let base = WalkerOptions::default();
    let set = |f: fn(&mut ControlParams)| {
        let mut c = three_speeds();
        f(&mut c);
        Some(c)
    };
    let bad = [
        WalkerOptions {
            ground: set(|c| c.forward_speed = -1.0),
            ..base
        },
        WalkerOptions {
            rising: set(|c| c.braking = f32::NAN),
            ..base
        },
        WalkerOptions {
            falling: set(|c| c.turn.gain = -1.0),
            ..base
        },
        WalkerOptions {
            ground: set(|c| c.tilt.tracking = f32::INFINITY),
            ..base
        },
        WalkerOptions {
            ground: set(|c| c.tilt.pitch_aim = f32::NAN),
            ..base
        },
        WalkerOptions {
            jump: JumpRule::Impulse {
                normal_weight: 0.0,
                up_weight: 0.0,
            },
            ..base
        },
        WalkerOptions {
            jump: JumpRule::Impulse {
                normal_weight: -1.0,
                up_weight: 2.0,
            },
            ..base
        },
        WalkerOptions {
            fall_drag: FallDragRule::Vertical { coefficient: -1.0 },
            ..base
        },
        WalkerOptions {
            fall_drag: FallDragRule::BodyUp {
                coefficient: f32::NAN,
            },
            ..base
        },
        WalkerOptions {
            contact: ContactRule::Normal { rest_speed: -1.0 },
            ..base
        },
        WalkerOptions {
            rotation: RotationRule::Attitude {
                max_rate: -1.0,
                tilt_up_weight: 1.0,
            },
            ..base
        },
        WalkerOptions {
            rotation: RotationRule::Attitude {
                max_rate: 1.0,
                tilt_up_weight: -1.0,
            },
            ..base
        },
        WalkerOptions {
            condition: ConditionRule::Clamp { non_finite: 1.5 },
            ..base
        },
        WalkerOptions {
            condition: ConditionRule::Clamp { non_finite: f32::NAN },
            ..base
        },
    ];
    for options in bad {
        assert_eq!(
            with(options).validate(),
            Err(WalkerError::BadParams),
            "{options:?}"
        );
    }
    // A negative lean is a direction, not an error.
    let lean = WalkerOptions {
        ground: set(|c| c.tilt.pitch_forward = -0.5),
        ..base
    };
    assert_eq!(with(lean).validate(), Ok(()));
    assert_eq!(with(everything()).validate(), Ok(()));
}

fn scenario(mode: Mode) -> u64 {
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"CHAROPTS"));
    for (kind, slope) in [0.0, 0.25, -0.75].into_iter().enumerate() {
        let ground = Ground {
            slope,
            ledge: Some((4.0, 2.0)),
        };
        let mut options = everything();
        if kind == 1 {
            options.fall_drag = FallDragRule::Vertical { coefficient: 0.0625 };
        }
        let p = with(options);
        p.hash_into(&mut mix);
        let mut rng = Rng::new(0x4f50_5449_4f4e + kind as u64);
        let mut input = WalkerInput::default();
        let mut s = resting();
        let mut seen = [false; 3];
        for i in 0u64..4096 {
            if i.is_multiple_of(16) {
                input.movement = [rng.f32() * 2.0 - 1.0, rng.f32() * 2.0 - 1.0];
                input.turn = rng.f32() * 2.0 - 1.0;
                input.aim = rng.f32() * 2.0 - 1.0;
                input.condition = rng.f32() * 1.25;
            }
            input.jump = rng.next_u32().is_multiple_of(41);
            let report = step(&p, &ground, &mut s, &input, tick(0.03125, mode)).expect("valid test fixture");
            seen[0] |= report.jumped;
            seen[1] |= report.landing.is_some();
            seen[2] |= s.grounded;
            s.hash_into(&mut mix);
            if let Some(impact) = report.landing {
                mix.f32(impact.speed);
            }
            if i.is_multiple_of(127) {
                let data = snapshot(&s, i).expect("valid test fixture");
                s = restore(&data).expect("valid test fixture").1;
            }
        }
        assert_eq!(seen, [true; 3], "the scenario jumps, lands and stands");
    }
    mix.finish()
}

#[test]
fn character_options_scenario() {
    let strict = scenario(Mode::Strict);
    assert_eq!(strict, scenario(Mode::Fast));
    println!("PLATFORM LEGS: character_options 0x{strict:016x}");
    assert_eq!(
        strict, 0x3e51_9ada_a166_86fc,
        "locked raw-state word for character_options"
    );
}
