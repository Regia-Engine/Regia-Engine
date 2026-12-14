// SPDX-License-Identifier: MPL-2.0
//! The mount's determinism golden (ADR-14257).
//!
//! One fixed scenario per joint order and provider (a parent that drives and turns, a target that
//! moves and stops, all four controllers, both stabilization modes, both parent samples) records every
//! tick's state bytes and report bits. A run in `Mode::Strict` and a run in `Mode::Fast` must agree
//! tick by tick on all of them, with the tick in the failure message: the mount step is scalar `f32`
//! code whose bits do not depend on the mode, and comparing raw bits (not a hash) keeps a signed zero
//! or a NaN payload visible. Halfway, the run snapshots its state and steps the restored copy, as a
//! peer that loaded a snapshot would.
//!
//! Each run also folds its ticks into one word and prints a `regia-mount-golden` line, and the word
//! must equal the locked word of its provider and order. `pinned_libm` pins the pinned math library's
//! trigonometry with the mount's operation order; `portable_trig` pins the polynomial provider with the
//! same order. The two providers are not expected to give equal words. The locked words were taken on
//! x86_64 Linux and confirmed on aarch64 (a static Android ELF under `qemu-aarch64`); the Windows,
//! Steam Deck, macOS and Android device legs are owed to the lead.
//!
//! The inputs come from a test-local generator, so the scenario needs no other crate.

use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::mount::{
    Aim, AngleLimit, AngleWrap, AxisSettings, JointOrder, LeadRule, MountHooks, MountSettings, MountState,
    ParentPoses, ParentSample, Stabilization, TargetRule, TargetState, TrackInput, Tracking, axis_quat,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig, StateHash};

/// Seed of the golden mix: `RGMOUNT1` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGMOUNT1");

/// Ticks per run.
const TICKS: u32 = 600;

/// The tick the run snapshots its state at and continues from the restored copy.
const RESUME_TICK: u32 = TICKS / 2;

/// Step length, seconds.
const DT: f32 = 1.0 / 60.0;

/// The locked word of `YawThenPitch` and of `PitchThenYaw` on `pinned_libm`.
const EXPECTED_PINNED_LIBM: [u64; 2] = [0x9fdf_e7e5_33e1_d652, 0x3ef2_1f02_b583_f47c];
/// The locked word of `YawThenPitch` and of `PitchThenYaw` on `portable_trig`.
const EXPECTED_PORTABLE_TRIG: [u64; 2] = [0xb70d_aac8_fe83_0c5a, 0xd028_2782_b543_bdc7];

/// A 64-bit xorshift generator: the scenario's only source of variation.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// A float in `[lo, hi)` from the top 24 bits.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() >> 40) as f32 / (1u32 << 24) as f32;
        lo + (hi - lo) * unit
    }
}

/// The scenario's [`Tracking::Hook`] controller: a spring-damper servo with fixed gains, so the hook
/// path of the step is part of the golden.
struct ServoHooks;

impl MountHooks for ServoHooks {
    fn track(&mut self, input: &TrackInput) -> f32 {
        input.rate + (60.0 * input.error - 12.0 * input.rate) * input.dt
    }
}

/// The settings of segment `k` (the scenario cycles every rule every 100 ticks).
fn settings(order: JointOrder, k: u32) -> MountSettings {
    let tracking = match k % 4 {
        0 => Tracking::RateLimited,
        1 => Tracking::Pd { kp: 120.0, kd: 18.0 },
        2 => Tracking::Snap,
        _ => Tracking::Hook,
    };
    MountSettings {
        order,
        yaw: AxisSettings {
            limit: if k.is_multiple_of(2) {
                AngleLimit::Unlimited
            } else {
                AngleLimit::Asymmetric { min: -2.5, max: 2.0 }
            },
            max_rate: Some(1.6),
            max_accel: Some(5.0),
            wrap: AngleWrap::Wrap,
            target_rule: TargetRule::Nearest,
            inertia: 4.0,
        },
        pitch: AxisSettings {
            limit: AngleLimit::Symmetric { half_range: 1.2 },
            max_rate: Some(1.1),
            max_accel: if k.is_multiple_of(3) { None } else { Some(3.0) },
            wrap: AngleWrap::Accumulate,
            target_rule: TargetRule::Nearest,
            inertia: 1.5,
        },
        tracking,
        stabilization: if k.is_multiple_of(2) {
            Stabilization::World
        } else {
            Stabilization::Parent
        },
        parent_sample: if k % 3 == 1 {
            ParentSample::AfterStep
        } else {
            ParentSample::BeforeStep
        },
        lead: LeadRule::Linear {
            projectile_speed: 120.0,
            iterations: 3,
        },
        base: Transform::new(Vec3::new(0.0, 1.2, 0.3), Quaternion::IDENTITY),
        inner_offset: Vec3::new(0.0, 0.35, -0.1),
        muzzle_offset: Vec3::new(0.0, 0.0, -3.0),
        gimbal_epsilon: 1.0e-6,
        ..MountSettings::default()
    }
}

fn bits3(v: Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

/// What one tick must reproduce bit for bit: the state's snapshot bytes and the report's floats.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tick {
    state: Vec<u8>,
    muzzle_p: [u32; 3],
    muzzle_q: [u32; 4],
    torque: [u32; 3],
    yaw_accel: u32,
    pitch_accel: u32,
    stops: u8,
}

/// One run: the golden word of `order` on `math` in `mode`, with every tick appended to `ticks`.
fn run<M: DetMath>(math: &M, mode: Mode, order: JointOrder, ticks: &mut Vec<Tick>) -> u64 {
    let _fp = mode.enter_step();
    let mut g = Gen(0x9e37_79b9_7f4a_7c15);
    let mut st = MountState::default();
    let mut hooks = ServoHooks;
    let mut mix = Mix::new(TAG);
    let (mut heading, mut tilt) = (0.0f32, 0.0f32);
    let mut pos = Vec3::ZERO;
    let mut target = TargetState {
        position: Vec3::new(40.0, 4.0, -60.0),
        velocity: Vec3::new(-6.0, 0.0, 2.0),
        acceleration: Vec3::ZERO,
    };
    for tick in 0..TICKS {
        let s = settings(order, tick / 100);
        let pose = |h: f32, t: f32, p: Vec3| {
            Transform::new(
                p,
                axis_quat(math, Vec3::Y, h).mul_quat(axis_quat(math, Vec3::X, t)),
            )
        };
        let before = pose(heading, tilt, pos);
        heading += g.range(-0.6, 0.9) * DT;
        tilt = 0.15 * g.range(-1.0, 1.0);
        pos += Vec3::new(g.range(0.0, 0.2), 0.0, g.range(-0.1, 0.1));
        let after = pose(heading, tilt, pos);
        target.position += target.velocity.scale(DT);
        if tick % 37 == 0 {
            target.velocity = Vec3::new(g.range(-10.0, 10.0), g.range(-1.0, 1.0), g.range(-10.0, 10.0));
        }
        let aim = match tick % 50 {
            0..=34 => Aim::Point(target),
            35..=44 => Aim::Hold,
            _ => Aim::Angles {
                yaw: g.range(-4.0, 4.0),
                pitch: g.range(-1.5, 1.5),
            },
        };
        if tick == RESUME_TICK {
            // The second half steps a restored copy of the state; its bytes re-encode to the same
            // snapshot and its tick joins the word.
            let bytes = snapshot(&st, u64::from(tick)).expect("snapshot");
            let (at, restored) = restore::<MountState>(&bytes).expect("mid-run snapshot restores");
            assert_eq!(at, u64::from(tick));
            assert_eq!(snapshot(&restored, at).expect("snapshot"), bytes);
            mix.u64(at);
            st = restored;
        }
        let r = s
            .step(&mut st, math, &mut hooks, ParentPoses { before, after }, &aim, DT)
            .expect("step");
        ticks.push(Tick {
            state: snapshot(&st, u64::from(tick)).expect("snapshot"),
            muzzle_p: bits3(r.muzzle.p),
            muzzle_q: [
                r.muzzle.q.v.x.to_bits(),
                r.muzzle.q.v.y.to_bits(),
                r.muzzle.q.v.z.to_bits(),
                r.muzzle.q.s.to_bits(),
            ],
            torque: bits3(r.reaction_torque),
            yaw_accel: r.yaw_accel.to_bits(),
            pitch_accel: r.pitch_accel.to_bits(),
            stops: u8::from(r.yaw_at_limit) | (u8::from(r.pitch_at_limit) << 1),
        });
        st.hash_into(&mut mix);
        r.muzzle.hash_into(&mut mix);
        r.reaction_torque.hash_into(&mut mix);
        mix.u64(u64::from(r.yaw_at_limit) | (u64::from(r.pitch_at_limit) << 1));
    }
    mix.finish()
}

/// The locked words of `math`, by joint order.
fn expected<M: DetMath>(math: &M) -> [u64; 2] {
    match math.name() {
        "pinned-libm" => EXPECTED_PINNED_LIBM,
        "portable-trig" => EXPECTED_PORTABLE_TRIG,
        other => panic!("no locked mount golden word for provider {other}"),
    }
}

fn check<M: DetMath>(math: &M) {
    for (i, order) in [JointOrder::YawThenPitch, JointOrder::PitchThenYaw]
        .into_iter()
        .enumerate()
    {
        let mut strict_ticks = Vec::new();
        let mut fast_ticks = Vec::new();
        let strict = run(math, Mode::Strict, order, &mut strict_ticks);
        let fast = run(math, Mode::Fast, order, &mut fast_ticks);
        println!(
            "regia-mount-golden provider={} order={order:?} strict={strict:#018x} fast={fast:#018x}",
            math.name()
        );
        assert_eq!(strict_ticks.len(), TICKS as usize);
        assert_eq!(fast_ticks.len(), TICKS as usize);
        for (tick, (a, b)) in strict_ticks.iter().zip(&fast_ticks).enumerate() {
            assert_eq!(
                a.state,
                b.state,
                "{} {order:?} tick {tick}: state bytes differ",
                math.name()
            );
            assert_eq!(
                a.muzzle_p,
                b.muzzle_p,
                "{} {order:?} tick {tick}: muzzle position differs",
                math.name()
            );
            assert_eq!(
                a.muzzle_q,
                b.muzzle_q,
                "{} {order:?} tick {tick}: muzzle rotation differs",
                math.name()
            );
            assert_eq!(
                a.torque,
                b.torque,
                "{} {order:?} tick {tick}: reaction torque differs",
                math.name()
            );
            assert_eq!(
                a.yaw_accel,
                b.yaw_accel,
                "{} {order:?} tick {tick}: yaw acceleration differs",
                math.name()
            );
            assert_eq!(
                a.pitch_accel,
                b.pitch_accel,
                "{} {order:?} tick {tick}: pitch acceleration differs",
                math.name()
            );
            assert_eq!(
                a.stops,
                b.stops,
                "{} {order:?} tick {tick}: stop flags differ",
                math.name()
            );
        }
        assert_eq!(
            strict,
            fast,
            "{} {order:?}: Strict and Fast words differ",
            math.name()
        );
        assert_eq!(
            strict,
            expected(math)[i],
            "{} {order:?}: the golden word moved",
            math.name()
        );
        let mut rerun_ticks = Vec::new();
        let rerun = run(math, Mode::Strict, order, &mut rerun_ticks);
        assert_eq!(strict, rerun, "{} {order:?}: a rerun moved", math.name());
        assert_eq!(
            strict_ticks,
            rerun_ticks,
            "{} {order:?}: a rerun moved a tick",
            math.name()
        );
    }
}

#[test]
fn mount_golden_pinned_libm_is_locked_and_strict_equals_fast() {
    check(&PinnedLibm);
}

#[test]
fn mount_golden_portable_trig_is_locked_and_strict_equals_fast() {
    check(&PortableTrig);
}
