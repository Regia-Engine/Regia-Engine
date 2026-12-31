// SPDX-License-Identifier: MPL-2.0
//! Unit, physics-accuracy, snapshot round-trip and determinism tests for gear, rack-and-pinion,
//! pulley and Hermite path joints.

use super::*;
use crate::constants::PI;
use crate::det_math::{Mode, PinnedLibm};
use crate::hash::StateHash;
use crate::linalg::Vec3;
use crate::state::{DetReadLimits, from_bytes, to_bytes};

const DT: f32 = 1.0 / 60.0;

fn run_gear_scene(ratio: f32, steps: usize) -> (JointHarness, HarnessBodyId, HarnessBodyId) {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let ground = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO)).expect("ground");
    let mut g1_def = HarnessBodyDef::solid_box(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(0.5, 0.5, 0.5), 2.0);
    g1_def.angular_velocity = Vec3::new(0.0, 0.0, 6.0);
    let g1 = h.create_body(&g1_def).expect("g1");
    let g2 = h
        .create_body(&HarnessBodyDef::solid_box(
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.5, 0.5, 0.5),
            2.0,
        ))
        .expect("g2");

    // Mount both gears on Z-axis revolute hinges to ground.
    let mut rev1 = RevoluteJointDef::default();
    rev1.base.local_frame_a.p = Vec3::new(-1.0, 0.0, 0.0);
    h.create_revolute_joint(ground, g1, &rev1).expect("hinge 1");

    let mut rev2 = RevoluteJointDef::default();
    rev2.base.local_frame_a.p = Vec3::new(1.0, 0.0, 0.0);
    h.create_revolute_joint(ground, g2, &rev2).expect("hinge 2");

    let gear_def = GearJointDef::from_axes(Vec3::Z, Vec3::Z, ratio).expect("gear def");
    let jid = h.create_gear_joint(g1, g2, &gear_def).expect("gear joint");
    assert_eq!(h.joint_type(jid).expect("type"), JointType::Gear);

    let math = PinnedLibm;
    for _ in 0..steps {
        h.step(DT, &math);
    }
    (h, g1, g2)
}

#[test]
fn gear_couples_angular_velocities_at_ratio_and_is_deterministic() {
    let (h1, g1, g2) = run_gear_scene(3.0, 120);
    let w1 = h1.angular_velocity(g1).expect("w1").z;
    let w2 = h1.angular_velocity(g2).expect("w2").z;
    assert!(w1.abs() > 0.5, "pinion must keep spinning: w1={w1}");
    // w1 + 3 * w2 = 0 => w2 = -w1 / 3.
    let err = (w1 + 3.0 * w2).abs();
    assert!(
        err < 1.0e-2,
        "gear ratio constraint violated: w1={w1}, w2={w2}, err={err}"
    );
    assert!(w1 * w2 < 0.0, "positive ratio spins gears in opposite directions");

    // Negative ratio spins gears in the same direction.
    let (h_same, ga, gb) = run_gear_scene(-2.0, 90);
    let wa = h_same.angular_velocity(ga).expect("wa").z;
    let wb = h_same.angular_velocity(gb).expect("wb").z;
    assert!(
        (wa - 2.0 * wb).abs() < 1.0e-2,
        "negative ratio failed: wa={wa}, wb={wb}"
    );
    assert!(wa * wb > 0.0, "negative ratio spins gears in same direction");

    // Exact determinism on two independent runs.
    let (h2, _, _) = run_gear_scene(3.0, 120);
    assert_eq!(
        h1.state_hash(),
        h2.state_hash(),
        "gear joint must be deterministic"
    );
}

#[test]
fn gear_from_teeth_and_validation() {
    let def = GearJointDef::from_teeth(Vec3::Z, Vec3::Z, 10, 30).expect("10:30 teeth");
    assert!((def.ratio - 3.0).abs() < 1.0e-6);
    assert_eq!(
        GearJointDef::from_teeth(Vec3::Z, Vec3::Z, 0, 30),
        Err(JointError::InvalidDef)
    );
    assert_eq!(
        GearJointDef::from_axes(Vec3::ZERO, Vec3::Z, 1.0),
        Err(JointError::InvalidDef)
    );
    assert_eq!(
        GearJointDef::from_axes(Vec3::Z, Vec3::Z, 0.0),
        Err(JointError::InvalidDef)
    );
}

fn run_rack_and_pinion_scene(ratio: f32, steps: usize) -> (JointHarness, HarnessBodyId, HarnessBodyId) {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let ground = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO)).expect("ground");
    let mut pinion_def = HarnessBodyDef::solid_box(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.4, 0.4, 0.4), 2.0);
    pinion_def.angular_velocity = Vec3::new(0.0, 0.0, 4.0);
    let pinion = h.create_body(&pinion_def).expect("pinion");
    let rack = h
        .create_body(&HarnessBodyDef::solid_box(
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(2.0, 0.2, 0.2),
            1.5,
        ))
        .expect("rack");

    let mut rev = RevoluteJointDef::default();
    rev.base.local_frame_a.p = Vec3::new(0.0, 1.0, 0.0);
    h.create_revolute_joint(ground, pinion, &rev)
        .expect("pinion hinge");

    let pris = PrismaticJointDef::default();
    h.create_prismatic_joint(ground, rack, &pris)
        .expect("rack slider");

    let rp_def = RackAndPinionJointDef::from_axes(Vec3::Z, Vec3::X, ratio).expect("rack def");
    let jid = h
        .create_rack_and_pinion_joint(pinion, rack, &rp_def)
        .expect("rack-and-pinion joint");
    assert_eq!(h.joint_type(jid).expect("type"), JointType::RackAndPinion);

    let math = PinnedLibm;
    for _ in 0..steps {
        h.step(DT, &math);
    }
    (h, pinion, rack)
}

#[test]
fn rack_and_pinion_converts_rotation_to_translation_and_is_deterministic() {
    let ratio = 2.0; // 2 rad/m => v_rack = w_pinion / 2
    let (h1, pinion, rack) = run_rack_and_pinion_scene(ratio, 90);
    let w = h1.angular_velocity(pinion).expect("w").z;
    let vx = h1.linear_velocity(rack).expect("vx").x;
    assert!(w > 0.2, "pinion should remain turning: w={w}");
    assert!(vx > 0.1, "rack should translate positively: vx={vx}");
    assert!(
        (w - ratio * vx).abs() < 2.0e-2,
        "rack-and-pinion constraint violated: w={w}, vx={vx}, ratio={ratio}"
    );
    let rack_x = h1.transform(rack).expect("rack tf").p.x;
    assert!(rack_x > 0.3, "rack should have moved along +X: x={rack_x}");

    let (h2, _, _) = run_rack_and_pinion_scene(ratio, 90);
    assert_eq!(
        h1.state_hash(),
        h2.state_hash(),
        "rack-and-pinion must be deterministic"
    );
}

#[test]
fn rack_and_pinion_from_teeth_and_validation() {
    let def = RackAndPinionJointDef::from_teeth(Vec3::Z, Vec3::X, 20, 10, 4.0).expect("teeth def");
    let expected = (2.0 * PI * 20.0) / (4.0 * 10.0);
    assert!((def.ratio - expected).abs() < 1.0e-5);
    assert_eq!(
        RackAndPinionJointDef::from_teeth(Vec3::Z, Vec3::X, 0, 10, 4.0),
        Err(JointError::InvalidDef)
    );
    assert_eq!(
        RackAndPinionJointDef::from_teeth(Vec3::Z, Vec3::X, 20, 10, 0.0),
        Err(JointError::InvalidDef)
    );
}

fn run_pulley_scene(
    mass_a: f32,
    mass_b: f32,
    ratio: f32,
    min_length: f32,
    max_length: f32,
    steps: usize,
) -> (JointHarness, HarnessBodyId, HarnessBodyId) {
    let mut h = JointHarness::new(Vec3::new(0.0, -9.81, 0.0), 6, Mode::Strict);
    let a = h
        .create_body(&HarnessBodyDef::solid_box(
            Vec3::new(-2.0, 6.0, 0.0),
            Vec3::new(0.3, 0.3, 0.3),
            mass_a,
        ))
        .expect("a");
    let b = h
        .create_body(&HarnessBodyDef::solid_box(
            Vec3::new(2.0, 6.0, 0.0),
            Vec3::new(0.3, 0.3, 0.3),
            mass_b,
        ))
        .expect("b");
    let def = PulleyJointDef {
        base: JointDef::default(),
        fixed_point_a: Vec3::new(-2.0, 10.0, 0.0),
        fixed_point_b: Vec3::new(2.0, 10.0, 0.0),
        ratio,
        min_length,
        max_length,
    };
    let jid = h.create_pulley_joint(a, b, &def).expect("pulley joint");
    assert_eq!(h.joint_type(jid).expect("type"), JointType::Pulley);
    let math = PinnedLibm;
    for _ in 0..steps {
        h.step(DT, &math);
    }
    (h, a, b)
}

#[test]
fn pulley_mechanical_advantage_and_rope_length_and_determinism() {
    // 2:1 mechanical advantage: 1 kg on A balances 2 kg on B.
    // Initial len_a = 4, len_b = 4, L = 4 + 2 * 4 = 12.
    let (h_bal, a_bal, b_bal) = run_pulley_scene(1.0, 2.0, 2.0, 12.0, 12.0, 120);
    let ya = h_bal.transform(a_bal).expect("a_bal").p.y;
    let yb = h_bal.transform(b_bal).expect("b_bal").p.y;
    assert!(
        (ya - 6.0).abs() < 0.08 && (yb - 6.0).abs() < 0.08,
        "2:1 balanced pulley drifted: ya={ya}, yb={yb}"
    );

    // Unbalanced: 2 kg on A lifts 2 kg on B with 2:1 ratio (A descends, B rises).
    let (h_lift, a_lift, b_lift) = run_pulley_scene(2.0, 2.0, 2.0, 0.0, -1.0, 90);
    let pa = h_lift.transform(a_lift).expect("a_lift").p;
    let pb = h_lift.transform(b_lift).expect("b_lift").p;
    assert!(pa.y < 5.0, "heavier side A should descend: ya2={}", pa.y);
    assert!(pb.y > 6.5, "lighter-equivalent side B should rise: yb2={}", pb.y);
    let len_a = (pa - Vec3::new(-2.0, 10.0, 0.0)).length();
    let len_b = (pb - Vec3::new(2.0, 10.0, 0.0)).length();
    let eff_len = len_a + 2.0 * len_b;
    assert!(
        eff_len <= 12.15,
        "effective rope length exceeded max_length=12: eff_len={eff_len}"
    );

    // Determinism across two runs.
    let (h_lift2, _, _) = run_pulley_scene(2.0, 2.0, 2.0, 0.0, -1.0, 90);
    assert_eq!(
        h_lift.state_hash(),
        h_lift2.state_hash(),
        "pulley joint must be deterministic"
    );
}

#[test]
fn path_joint_follows_hermite_curve_motor_and_rotation_modes() {
    // Curved Hermite arc in XZ plane.
    let path = HermitePath::from_positions(
        &[
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(2.0, 0.0, 1.0),
            Vec3::new(4.0, 0.0, 4.0),
        ],
        Vec3::Y,
        false,
    )
    .expect("hermite path");

    let run = |rot_mode: PathRotationConstraintType| {
        let mut h = JointHarness::new(Vec3::new(0.0, -9.81, 0.0), 6, Mode::Strict);
        let track = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO)).expect("track");
        let cart = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(0.3, 0.3, 0.3),
                1.5,
            ))
            .expect("cart");
        let def = PathJointDef {
            base: JointDef::default(),
            path: path.clone(),
            path_fraction: 0.0,
            max_friction_force: 0.0,
            motor_settings: MotorSettings {
                spring: SpringSettings::frequency_and_damping(4.0, 1.0),
                min_force_limit: -200.0,
                max_force_limit: 200.0,
                min_torque_limit: -200.0,
                max_torque_limit: 200.0,
            },
            motor_state: MotorState::Velocity,
            target_velocity: 2.5,
            target_path_fraction: 0.0,
            rotation_constraint: rot_mode,
        };
        let jid = h.create_path_joint(track, cart, &def).expect("path joint");
        assert_eq!(h.joint_type(jid).expect("type"), JointType::Path);
        let math = PinnedLibm;
        for _ in 0..90 {
            h.step(DT, &math);
        }
        (h, cart, jid)
    };

    let (h1, cart, jid) = run(PathRotationConstraintType::ConstrainToPath);
    let frac = h1.path_joint_fraction(jid).expect("fraction");
    assert!(frac > 0.5, "motor should advance cart along path: frac={frac}");
    let sample = path.evaluate(frac);
    let tf = h1.transform(cart).expect("cart tf");
    let off_curve = (tf.p - sample.position).length();
    assert!(
        off_curve < 0.08,
        "cart drifted off Hermite curve: pos={:?}, curve={:?}, err={off_curve}",
        tf.p,
        sample.position
    );
    // In ConstrainToPath mode, cart's local X axis aligns with path tangent.
    let cart_x = tf.q.rotate(Vec3::X);
    let align = cart_x.dot(sample.tangent);
    assert!(
        align > 0.95,
        "ConstrainToPath should align cart X with path tangent: align={align}"
    );

    // FullyConstrained locks cart orientation to track (identity).
    let (h_full, cart_full, _) = run(PathRotationConstraintType::FullyConstrained);
    let full_x = h_full.transform(cart_full).expect("full tf").q.rotate(Vec3::X);
    assert!(
        full_x.dot(Vec3::X) > 0.98,
        "FullyConstrained should keep cart aligned with track: full_x={full_x:?}"
    );

    // Determinism on two runs.
    let (h2, _, _) = run(PathRotationConstraintType::ConstrainToPath);
    assert_eq!(
        h1.state_hash(),
        h2.state_hash(),
        "path joint must be deterministic"
    );
}

#[test]
fn path_joint_looped_and_position_motor_and_all_rotation_modes() {
    let loop_path = HermitePath::from_positions(
        &[
            Vec3::new(2.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 2.0),
            Vec3::new(-2.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, -2.0),
        ],
        Vec3::Y,
        true,
    )
    .expect("loop path");

    for mode in [
        PathRotationConstraintType::Free,
        PathRotationConstraintType::ConstrainAroundTangent,
        PathRotationConstraintType::ConstrainAroundNormal,
        PathRotationConstraintType::ConstrainAroundBinormal,
        PathRotationConstraintType::ConstrainToPath,
        PathRotationConstraintType::FullyConstrained,
    ] {
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let track = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO)).expect("track");
        let cart = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(2.0, 0.0, 0.0),
                Vec3::new(0.25, 0.25, 0.25),
                1.0,
            ))
            .expect("cart");
        let def = PathJointDef {
            base: JointDef::default(),
            path: loop_path.clone(),
            path_fraction: 0.0,
            max_friction_force: 0.0,
            motor_settings: MotorSettings {
                spring: SpringSettings::frequency_and_damping(3.0, 1.0),
                min_force_limit: -150.0,
                max_force_limit: 150.0,
                min_torque_limit: -150.0,
                max_torque_limit: 150.0,
            },
            motor_state: MotorState::Position,
            target_velocity: 0.0,
            target_path_fraction: 1.5,
            rotation_constraint: mode,
        };
        let jid = h.create_path_joint(track, cart, &def).expect("loop path joint");
        let math = PinnedLibm;
        for _ in 0..150 {
            h.step(DT, &math);
        }
        let frac = h.path_joint_fraction(jid).expect("frac");
        assert!(
            (frac - 1.5).abs() < 0.15,
            "mode {mode:?} position motor missed target 1.5: frac={frac}"
        );
        let pos = h.transform(cart).expect("cart tf").p;
        let on_curve = loop_path.evaluate(frac).position;
        assert!(
            (pos - on_curve).length() < 0.1,
            "mode {mode:?} drifted off loop: err={}",
            (pos - on_curve).length()
        );
    }
}

#[test]
fn det_state_roundtrip_matches_uninterrupted_run_for_all_four_joints() {
    let build = || {
        let mut h = JointHarness::new(Vec3::new(0.0, -9.81, 0.0), 4, Mode::Strict);
        let ground = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO)).expect("ground");

        // 1. Gear pair
        let mut g1_d = HarnessBodyDef::solid_box(Vec3::new(-5.0, 2.0, 0.0), Vec3::new(0.3, 0.3, 0.3), 1.0);
        g1_d.angular_velocity = Vec3::new(0.0, 0.0, 5.0);
        let g1 = h.create_body(&g1_d).expect("g1");
        let g2 = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(-3.0, 2.0, 0.0),
                Vec3::new(0.3, 0.3, 0.3),
                1.0,
            ))
            .expect("g2");
        let mut r1 = RevoluteJointDef::default();
        r1.base.local_frame_a.p = Vec3::new(-5.0, 2.0, 0.0);
        h.create_revolute_joint(ground, g1, &r1).expect("r1");
        let mut r2 = RevoluteJointDef::default();
        r2.base.local_frame_a.p = Vec3::new(-3.0, 2.0, 0.0);
        h.create_revolute_joint(ground, g2, &r2).expect("r2");
        let gd = GearJointDef::from_axes(Vec3::Z, Vec3::Z, 2.0).expect("gd");
        h.create_gear_joint(g1, g2, &gd).expect("gear");

        // 2. Rack and pinion
        let mut p_d = HarnessBodyDef::solid_box(Vec3::new(0.0, 3.0, 0.0), Vec3::new(0.3, 0.3, 0.3), 1.0);
        p_d.angular_velocity = Vec3::new(0.0, 0.0, 3.0);
        let pin = h.create_body(&p_d).expect("pin");
        let rack = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(0.0, 2.0, 0.0),
                Vec3::new(0.3, 0.3, 0.3),
                1.0,
            ))
            .expect("rack");
        let mut rp_rev = RevoluteJointDef::default();
        rp_rev.base.local_frame_a.p = Vec3::new(0.0, 3.0, 0.0);
        h.create_revolute_joint(ground, pin, &rp_rev).expect("rp_rev");
        let mut rp_pris = PrismaticJointDef::default();
        rp_pris.base.local_frame_a.p = Vec3::new(0.0, 2.0, 0.0);
        h.create_prismatic_joint(ground, rack, &rp_pris).expect("rp_pris");
        let rpd = RackAndPinionJointDef::from_axes(Vec3::Z, Vec3::X, 1.5).expect("rpd");
        h.create_rack_and_pinion_joint(pin, rack, &rpd).expect("rp");

        // 3. Pulley
        let pa = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(4.0, 4.0, 0.0),
                Vec3::new(0.25, 0.25, 0.25),
                1.5,
            ))
            .expect("pa");
        let pb = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(6.0, 4.0, 0.0),
                Vec3::new(0.25, 0.25, 0.25),
                2.0,
            ))
            .expect("pb");
        let pul = PulleyJointDef {
            base: JointDef::default(),
            fixed_point_a: Vec3::new(4.0, 8.0, 0.0),
            fixed_point_b: Vec3::new(6.0, 8.0, 0.0),
            ratio: 1.5,
            min_length: 0.0,
            max_length: -1.0,
        };
        h.create_pulley_joint(pa, pb, &pul).expect("pulley");

        // 4. Path
        let cart = h
            .create_body(&HarnessBodyDef::solid_box(
                Vec3::new(0.0, 0.0, 4.0),
                Vec3::new(0.25, 0.25, 0.25),
                1.0,
            ))
            .expect("cart");
        let curve = HermitePath::from_positions(
            &[
                Vec3::new(0.0, 0.0, 4.0),
                Vec3::new(2.0, 1.0, 5.0),
                Vec3::new(4.0, 0.0, 6.0),
            ],
            Vec3::Y,
            false,
        )
        .expect("curve");
        let pdef = PathJointDef {
            base: JointDef::default(),
            path: curve,
            path_fraction: 0.0,
            motor_state: MotorState::Velocity,
            target_velocity: 2.0,
            motor_settings: MotorSettings {
                spring: SpringSettings::frequency_and_damping(4.0, 1.0),
                min_force_limit: -100.0,
                max_force_limit: 100.0,
                min_torque_limit: -100.0,
                max_torque_limit: 100.0,
            },
            rotation_constraint: PathRotationConstraintType::ConstrainToPath,
            ..PathJointDef::default()
        };
        h.create_path_joint(ground, cart, &pdef).expect("path");
        h
    };

    let math = PinnedLibm;
    let mut full = build();
    for _ in 0..80 {
        full.step(DT, &math);
    }

    let mut resumed = build();
    for _ in 0..40 {
        resumed.step(DT, &math);
    }
    let snap = to_bytes(&resumed).expect("save DetState");
    let mut loaded: JointHarness = from_bytes(&snap, DetReadLimits::default()).expect("load DetState");
    for _ in 0..40 {
        loaded.step(DT, &math);
    }

    assert_eq!(
        full.state_hash(),
        loaded.state_hash(),
        "mid-run DetState save/load must bit-match uninterrupted run"
    );
}

#[test]
fn moving_pulley_points_keeps_the_measured_rope_and_impulses() {
    let mut j = super::pulley::PulleyJoint::from_def(&PulleyJointDef::default()).expect("pulley");
    j.max_length = 8.0;
    j.lengths_resolved = true;
    j.upper.total_lambda = 3.0;
    let (a, b) = (Vec3::new(1.0, 2.0, 3.0), Vec3::new(4.0, 5.0, 6.0));
    j.set_fixed_points(a, b).expect("finite points");
    assert_eq!((j.fixed_point_a, j.fixed_point_b), (a, b));
    assert_eq!((j.max_length, j.upper.total_lambda), (8.0, 3.0));
    assert!(j.lengths_resolved);

    let bad = Vec3::new(f32::NAN, 0.0, 0.0);
    assert_eq!(j.set_fixed_points(bad, b), Err(JointError::InvalidDef));
    assert_eq!(j.set_fixed_points(a, bad), Err(JointError::InvalidDef));
    assert_eq!(
        (j.fixed_point_a, j.fixed_point_b),
        (a, b),
        "a rejected move changes nothing"
    );
}
