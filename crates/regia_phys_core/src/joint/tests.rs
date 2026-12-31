// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// shared/human.c (the ragdoll bones, frames and limits), MIT licence.
//! Joint acceptance tests on the standalone [`JointHarness`].

use super::*;
use crate::det_math::{DetMath, Mode, PinnedLibm};
use crate::float::det_max;
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::state::{DetReadLimits, from_bytes, to_bytes};
use core::f32::consts::FRAC_1_SQRT_2;

type R = Result<(), JointError>;

const DT: f32 = 1.0 / 60.0;
const GRAVITY: Vec3 = Vec3::new(0.0, -10.0, 0.0);
const MATH: &PinnedLibm = &PinnedLibm;
const DEG: f32 = PI / 180.0;

fn frame(p: Vec3) -> Transform {
    Transform::new(p, Quaternion::IDENTITY)
}

fn frame_q(p: Vec3, q: Quaternion) -> Transform {
    Transform::new(p, q)
}

fn base(a: Vec3, b: Vec3) -> JointDef {
    JointDef {
        local_frame_a: frame(a),
        local_frame_b: frame(b),
        ..JointDef::default()
    }
}

/// Rotation by 90 degrees about x: frame z points along world -y.
fn z_down() -> Quaternion {
    let h = FRAC_1_SQRT_2;
    Quaternion::new(Vec3::new(h, 0.0, 0.0), h)
}

/// Rotation by -90 degrees about z: frame x points along world -y.
fn x_down() -> Quaternion {
    let h = FRAC_1_SQRT_2;
    Quaternion::new(Vec3::new(0.0, 0.0, -h), h)
}

fn small_box(p: Vec3) -> HarnessBodyDef {
    HarnessBodyDef::solid_box(p, Vec3::new(0.1, 0.1, 0.1), 1.0)
}

fn run(h: &mut JointHarness, steps: usize) {
    for _ in 0..steps {
        h.step(DT, MATH);
    }
}

/// Oscillation frequency of a sampled signal from its zero crossings (linear interpolation).
fn frequency(samples: &[f32], dt: f32) -> f32 {
    let mut crossings = Vec::new();
    for (k, pair) in samples.windows(2).enumerate() {
        let (s0, s1) = (pair[0], pair[1]);
        if (s0 < 0.0 && s1 >= 0.0) || (s0 > 0.0 && s1 <= 0.0) {
            let t = s0 / (s0 - s1);
            crossings.push((k as f32 + t) * dt);
        }
    }
    assert!(crossings.len() >= 3, "too few crossings: {}", crossings.len());
    let span = crossings[crossings.len() - 1] - crossings[0];
    (crossings.len() - 1) as f32 / (2.0 * span)
}

fn assert_hz(measured: f32, hz: f32, what: &str) {
    let err = (measured - hz).abs() / hz;
    println!(
        "{what}: spring {measured:.4} Hz for {hz} Hz ({:.2} %)",
        100.0 * err
    );
    assert!(err < 0.05, "{what}: {measured} Hz vs {hz} Hz");
}

// ---------------------------------------------------------------------------------------------
// Chains

/// A chain of `n` links of length `len` hanging straight down from a static anchor at the origin.
struct Chain {
    h: JointHarness,
    links: Vec<HarnessBodyId>,
    joints: Vec<JointId>,
    len: f32,
}

#[derive(Clone, Copy)]
enum ChainJoint {
    Revolute { limit: Option<f32> },
    Spherical { cone: f32, twist: f32 },
}

fn chain(
    n: usize,
    len: f32,
    end_mass: f32,
    substeps: u32,
    hertz: f32,
    kind: ChainJoint,
) -> Result<Chain, JointError> {
    let mut h = JointHarness::new(GRAVITY, substeps, Mode::Strict);
    let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let half = Vec3::new(0.05, 0.5 * len, 0.05);
    let mut links = Vec::new();
    let mut joints = Vec::new();
    let mut prev = anchor;
    for i in 0..n {
        let mass = if i + 1 == n { end_mass } else { 1.0 };
        let p = Vec3::new(0.0, -(i as f32 + 0.5) * len, 0.0);
        let link = h.create_body(&HarnessBodyDef::solid_box(p, half, mass))?;
        let pa = if i == 0 {
            Vec3::ZERO
        } else {
            Vec3::new(0.0, -0.5 * len, 0.0)
        };
        let pb = Vec3::new(0.0, 0.5 * len, 0.0);
        let id = match kind {
            ChainJoint::Revolute { limit } => {
                let def = RevoluteJointDef {
                    base: JointDef {
                        constraint_hertz: hertz,
                        ..base(pa, pb)
                    },
                    enable_limit: limit.is_some(),
                    lower_angle: -limit.unwrap_or(0.0),
                    upper_angle: limit.unwrap_or(0.0),
                    ..RevoluteJointDef::default()
                };
                h.create_revolute_joint(prev, link, &def)?
            }
            ChainJoint::Spherical { cone, twist } => {
                let def = SphericalJointDef {
                    base: JointDef {
                        local_frame_a: frame_q(pa, z_down()),
                        local_frame_b: frame_q(pb, z_down()),
                        constraint_hertz: hertz,
                        ..JointDef::default()
                    },
                    enable_cone_limit: true,
                    cone_angle: cone,
                    enable_twist_limit: true,
                    lower_twist_angle: -twist,
                    upper_twist_angle: twist,
                    ..SphericalJointDef::default()
                };
                h.create_spherical_joint(prev, link, &def)?
            }
        };
        links.push(link);
        joints.push(id);
        prev = link;
    }
    Ok(Chain {
        h,
        links,
        joints,
        len,
    })
}

impl Chain {
    /// Relative stretch: the anchor-to-tip distance over the nominal chain length, minus one.
    fn stretch(&self) -> Result<f32, JointError> {
        let tip_link = self.links[self.links.len() - 1];
        let tip = self
            .h
            .transform(tip_link)?
            .apply(Vec3::new(0.0, -0.5 * self.len, 0.0));
        let nominal = self.len * self.links.len() as f32;
        Ok(tip.length() / nominal - 1.0)
    }

    fn worst_separation(&self) -> Result<f32, JointError> {
        let mut worst = 0.0f32;
        for &j in &self.joints {
            worst = det_max(worst, self.h.joint_separation(j)?.length());
        }
        Ok(worst)
    }
}

#[test]
fn revolute_chain_of_twenty_stretches_under_one_percent() -> R {
    let mut c = chain(20, 0.5, 1.0, 4, 60.0, ChainJoint::Revolute { limit: None })?;
    run(&mut c.h, 300);
    let stretch = c.stretch()?;
    println!(
        "20-link revolute chain: stretch {:.4} %, worst joint gap {:.2e} m",
        100.0 * stretch,
        c.worst_separation()?
    );
    assert!(stretch.abs() < 0.01, "stretch {stretch}");
    Ok(())
}

/// A 50 m/s hit on the end link of a 20-link chain, then 4 s of stepping.
struct Hit {
    /// Worst angle past a limit, radians.
    angle: f32,
    /// Step of the worst angle, counted from the hit.
    angle_step: usize,
    /// Worst angle past a limit from 0.25 s after the hit on.
    late_angle: f32,
    /// Worst joint separation, meters.
    gap: f32,
    /// Worst joint separation from 0.25 s after the hit on, meters.
    late_gap: f32,
}

fn chain_hit(kind: ChainJoint, substeps: u32, hertz: f32) -> Result<Hit, JointError> {
    let mut c = chain(20, 0.5, 1.0, substeps, hertz, kind)?;
    run(&mut c.h, 60);
    let end = c.links[c.links.len() - 1];
    c.h.set_linear_velocity(end, Vec3::new(50.0, 0.0, 0.0))?;
    let mut hit = Hit {
        angle: 0.0,
        angle_step: 0,
        late_angle: 0.0,
        gap: 0.0,
        late_gap: 0.0,
    };
    for step in 0..240 {
        c.h.step(DT, MATH);
        let mut worst_angle = 0.0f32;
        for &j in &c.joints {
            let excess = match kind {
                ChainJoint::Revolute { limit } => {
                    let lim = limit.unwrap_or(PI);
                    let a = c.h.joint_angle(j, MATH)?;
                    det_max(a - lim, -lim - a)
                }
                ChainJoint::Spherical { cone, twist } => {
                    let (swing, tw) = c.h.joint_swing_twist(j, MATH)?;
                    det_max(swing - cone, det_max(tw - twist, -twist - tw))
                }
            };
            worst_angle = det_max(worst_angle, excess);
        }
        let gap = c.worst_separation()?;
        if worst_angle > hit.angle {
            hit.angle = worst_angle;
            hit.angle_step = step;
        }
        hit.gap = det_max(hit.gap, gap);
        if step >= 15 {
            hit.late_angle = det_max(hit.late_angle, worst_angle);
            hit.late_gap = det_max(hit.late_gap, gap);
        }
    }
    Ok(hit)
}

/// Substep counts and joint stiffness the hit tests sweep at a 60 Hz step: the default 4/60
/// profile, the joint-heavy 6/90 profile, more substeps at 60 Hz, and stiffer quarter-rate clamps.
const HIT_SWEEP: [(u32, f32); 6] = [
    (
        JointProfile::DEFAULT.substeps,
        JointProfile::DEFAULT.constraint_hertz,
    ),
    (
        JointProfile::JOINT_HEAVY.substeps,
        JointProfile::JOINT_HEAVY.constraint_hertz,
    ),
    (8, 60.0),
    (16, 60.0),
    (8, 120.0),
    (16, 240.0),
];

/// The 2 degree late-window acceptance bar for a joint limit after a 50 m/s hit (ADR-14228).
const HIT_BAR_ANGLE: f32 = 2.0 * DEG;
/// The 1 cm late-window acceptance bar for a joint's anchor separation after a 50 m/s hit (ADR-14228).
const HIT_BAR_GAP: f32 = 0.01;

/// Prints the chain hit over [`HIT_SWEEP`] and returns the default (4 substeps, 60 Hz) case.
fn report_hit(what: &str, kind: ChainJoint) -> Result<Hit, JointError> {
    let mut first = None;
    for (substeps, hertz) in HIT_SWEEP {
        let hit = chain_hit(kind, substeps, hertz)?;
        println!(
            "{what} chain hit at 50 m/s, {substeps} substeps, {hertz} Hz: worst {:.3} deg past a \
             limit at step {}, worst gap {:.4} m; from 0.25 s on {:.3} deg, {:.4} m",
            hit.angle / DEG,
            hit.angle_step,
            hit.gap,
            hit.late_angle / DEG,
            hit.late_gap
        );
        first.get_or_insert(hit);
    }
    first.ok_or(JointError::InvalidJoint)
}

const REVOLUTE_CHAIN: ChainJoint = ChainJoint::Revolute { limit: Some(0.3) };
const SPHERICAL_CHAIN: ChainJoint = ChainJoint::Spherical {
    cone: 0.3,
    twist: 0.2,
};

// The `*_holds_*` tests keep the measured default 4/60 peak and late values as regression bounds;
// the `*_meets_the_hit_bar` tests enforce the 2 degree / 1 cm late-window acceptance bar (from
// 0.25 s after the hit) and peak regression bounds at `JointProfile::JOINT_HEAVY` (ADR-14228).

#[test]
fn revolute_chain_holds_its_limits_after_a_hit() -> R {
    let hit = report_hit("revolute", REVOLUTE_CHAIN)?;
    // Measured at default 4/60: peak 4.776 deg, 0.0742 m; late 3.027 deg, 0.0111 m.
    assert!(hit.angle < 5.5 * DEG, "{} deg past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.085, "{} m gap", hit.gap);
    assert!(
        hit.late_angle < 3.4 * DEG,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < 0.013, "{} m late gap", hit.late_gap);
    Ok(())
}

#[test]
fn spherical_chain_holds_its_cone_and_twist_after_a_hit() -> R {
    let hit = report_hit("spherical", SPHERICAL_CHAIN)?;
    // Measured at default 4/60: peak 4.557 deg, 0.0703 m; late 3.042 deg, 0.0111 m.
    assert!(hit.angle < 5.5 * DEG, "{} deg past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.085, "{} m gap", hit.gap);
    assert!(
        hit.late_angle < 3.4 * DEG,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < 0.013, "{} m late gap", hit.late_gap);
    Ok(())
}

#[test]
fn revolute_chain_meets_the_hit_bar() -> R {
    let p = JointProfile::JOINT_HEAVY;
    let hit = chain_hit(REVOLUTE_CHAIN, p.substeps, p.constraint_hertz)?;
    // Late-window acceptance bar at 6/90 (measured: 1.831 deg, 0.0045 m).
    assert!(
        hit.late_angle < HIT_BAR_ANGLE,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < HIT_BAR_GAP, "{} m late gap", hit.late_gap);
    // Hit-step peak regression bounds at 6/90 (measured: 2.456 deg, 0.0335 m).
    assert!(hit.angle < 2.8 * DEG, "{} deg peak past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.038, "{} m peak gap", hit.gap);
    Ok(())
}

#[test]
fn spherical_chain_meets_the_hit_bar() -> R {
    let p = JointProfile::JOINT_HEAVY;
    let hit = chain_hit(SPHERICAL_CHAIN, p.substeps, p.constraint_hertz)?;
    // Late-window acceptance bar at 6/90 (measured: 1.831 deg, 0.0045 m).
    assert!(
        hit.late_angle < HIT_BAR_ANGLE,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < HIT_BAR_GAP, "{} m late gap", hit.late_gap);
    // Hit-step peak regression bounds at 6/90 (measured: 2.456 deg, 0.0335 m).
    assert!(hit.angle < 2.8 * DEG, "{} deg peak past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.038, "{} m peak gap", hit.gap);
    Ok(())
}

#[test]
fn heavy_end_chain_stretch_at_four_and_eight_substeps() -> R {
    let mut stretches = Vec::new();
    for substeps in [4, 8] {
        let mut c = chain(
            10,
            0.5,
            100.0,
            substeps,
            60.0,
            ChainJoint::Revolute { limit: None },
        )?;
        run(&mut c.h, 300);
        let s = c.stretch()?;
        println!(
            "10-link chain, 100:1 end mass, {substeps} substeps: stretch {:.4} %",
            100.0 * s
        );
        assert!(s.is_finite());
        stretches.push(s);
    }
    // A soft joint's steady sag under a constant load is set by its constraint stiffness
    // (`constraint_hertz`), not by the substep count, so both counts are recorded and bounded alike.
    for s in stretches {
        assert!(s.abs() < 0.05, "stretch {s}");
    }
    Ok(())
}

#[test]
fn weld_beam_droop_is_finite_and_downward() -> R {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let wall = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let mut prev = wall;
    let mut last = wall;
    for i in 0..10 {
        let p = Vec3::new(0.5 * i as f32 + 0.25, 0.0, 0.0);
        let b = h.create_body(&HarnessBodyDef::solid_box(p, Vec3::new(0.25, 0.05, 0.05), 1.0))?;
        let pa = if i == 0 {
            Vec3::ZERO
        } else {
            Vec3::new(0.25, 0.0, 0.0)
        };
        h.create_weld_joint(
            prev,
            b,
            &WeldJointDef {
                base: base(pa, Vec3::new(-0.25, 0.0, 0.0)),
                ..WeldJointDef::default()
            },
        )?;
        prev = b;
        last = b;
    }
    run(&mut h, 300);
    let tip = h.transform(last)?.apply(Vec3::new(0.25, 0.0, 0.0));
    println!(
        "10-body weld beam, 4 substeps: tip droop {:.4} m over 5 m",
        -tip.y
    );
    assert!(tip.is_finite() && tip.y < 0.0);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Per-joint error after settling

/// A damped pendulum: a 1 m rod lying along +x from a static body at the origin, joined at the origin.
fn pendulum() -> Result<(JointHarness, HarnessBodyId, HarnessBodyId), JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        linear_damping: 0.5,
        angular_damping: 2.0,
        ..HarnessBodyDef::solid_box(Vec3::new(0.5, 0.0, 0.0), Vec3::new(0.5, 0.05, 0.05), 1.0)
    })?;
    Ok((h, a, b))
}

fn pivot() -> JointDef {
    base(Vec3::ZERO, Vec3::new(-0.5, 0.0, 0.0))
}

/// A 1 m rod hanging straight down from a static body at the origin, joined at the origin: the joint
/// carries the rod's weight along the rod, with no lever.
fn hanging() -> Result<(JointHarness, HarnessBodyId, HarnessBodyId), JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        linear_damping: 0.5,
        angular_damping: 2.0,
        ..HarnessBodyDef::solid_box(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.05, 0.5, 0.05), 1.0)
    })?;
    Ok((h, a, b))
}

fn hang_pivot() -> JointDef {
    base(Vec3::ZERO, Vec3::new(0.0, 0.5, 0.0))
}

/// Largest value of `err` over the last 60 of 600 steps.
fn settled_error(
    h: &mut JointHarness,
    err: impl Fn(&JointHarness) -> Result<f32, JointError>,
) -> Result<f32, JointError> {
    run(h, 540);
    let mut worst = 0.0f32;
    for _ in 0..60 {
        h.step(DT, MATH);
        worst = det_max(worst, err(h)?);
    }
    Ok(worst)
}

fn rotation_error(h: &JointHarness, j: JointId) -> Result<f32, JointError> {
    Ok(2.0 * h.joint_relative_rotation(j)?.v.length())
}

fn report_error(what: &str, e: f32) {
    println!("{what}: settled error {e:.3e}");
    assert!(e < 1e-3, "{what}: error {e}");
}

#[test]
fn revolute_settles() -> R {
    let (mut h, a, b) = pendulum()?;
    let j = h.create_revolute_joint(
        a,
        b,
        &RevoluteJointDef {
            base: pivot(),
            ..RevoluteJointDef::default()
        },
    )?;
    let e = settled_error(&mut h, |h| {
        let q = h.joint_relative_rotation(j)?;
        Ok(h.joint_separation(j)?.length() + 2.0 * Vec3::new(q.v.x, q.v.y, 0.0).length())
    })?;
    report_error("revolute", e);
    Ok(())
}

#[test]
fn spherical_settles() -> R {
    let (mut h, a, b) = pendulum()?;
    let j = h.create_spherical_joint(
        a,
        b,
        &SphericalJointDef {
            base: pivot(),
            ..SphericalJointDef::default()
        },
    )?;
    let e = settled_error(&mut h, |h| Ok(h.joint_separation(j)?.length()))?;
    report_error("spherical", e);
    Ok(())
}

#[test]
fn weld_settles() -> R {
    let (mut h, a, b) = hanging()?;
    let j = h.create_weld_joint(
        a,
        b,
        &WeldJointDef {
            base: hang_pivot(),
            ..WeldJointDef::default()
        },
    )?;
    let e = settled_error(&mut h, |h| {
        Ok(h.joint_separation(j)?.length() + rotation_error(h, j)?)
    })?;
    report_error("weld", e);
    Ok(())
}

#[test]
fn prismatic_settles() -> R {
    let (mut h, a, b) = hanging()?;
    let def = PrismaticJointDef {
        base: hang_pivot(),
        enable_spring: true,
        hertz: 1.0,
        damping_ratio: 1.0,
        ..PrismaticJointDef::default()
    };
    let j = h.create_prismatic_joint(a, b, &def)?;
    let e = settled_error(&mut h, |h| {
        let d = h.joint_separation(j)?;
        let axis = h.joint_frames(j)?.0.q.rotate(Vec3::X);
        Ok((d - axis.scale(d.dot(axis))).length() + rotation_error(h, j)?)
    })?;
    report_error("prismatic", e);
    Ok(())
}

#[test]
fn distance_settles() -> R {
    let (mut h, a, b) = pendulum()?;
    let def = DistanceJointDef {
        base: base(Vec3::ZERO, Vec3::ZERO),
        length: 0.5,
        ..DistanceJointDef::default()
    };
    let j = h.create_distance_joint(a, b, &def)?;
    let e = settled_error(&mut h, |h| Ok((h.joint_separation(j)?.length() - 0.5).abs()))?;
    report_error("distance", e);
    Ok(())
}

#[test]
fn wheel_settles() -> R {
    let (mut h, a, b) = hanging()?;
    let def = WheelJointDef {
        base: hang_pivot(),
        suspension_damping_ratio: 1.0,
        ..WheelJointDef::default()
    };
    let j = h.create_wheel_joint(a, b, &def)?;
    let e = settled_error(&mut h, |h| {
        let d = h.joint_separation(j)?;
        let axis = h.joint_frames(j)?.0.q.rotate(Vec3::X);
        Ok((d - axis.scale(d.dot(axis))).length())
    })?;
    report_error("wheel", e);
    Ok(())
}

#[test]
fn motor_joint_settles_on_its_springs() -> R {
    let (mut h, a, b) = hanging()?;
    let def = MotorJointDef {
        base: hang_pivot(),
        linear_hertz: 30.0,
        linear_damping_ratio: 1.0,
        max_spring_force: 1.0e6,
        angular_hertz: 30.0,
        angular_damping_ratio: 1.0,
        max_spring_torque: 1.0e6,
        ..MotorJointDef::default()
    };
    let j = h.create_motor_joint(a, b, &def)?;
    let e = settled_error(&mut h, |h| Ok(h.joint_separation(j)?.length()))?;
    // A 30 Hz spring under 10 m/s^2 sags g / (2 pi f)^2 = 2.8e-4 m by design.
    report_error("motor", e);
    Ok(())
}

#[test]
fn filter_joint_applies_no_impulse() -> R {
    let (mut h, a, b) = pendulum()?;
    // An identical body with no joint falls alongside as the reference.
    let twin = h.create_body(&HarnessBodyDef {
        linear_damping: 0.5,
        angular_damping: 2.0,
        ..HarnessBodyDef::solid_box(Vec3::new(0.5, 0.0, 5.0), Vec3::new(0.5, 0.05, 0.05), 1.0)
    })?;
    let j = h.create_filter_joint(a, b, &pivot())?;
    assert_eq!(h.joint_type(j)?, JointType::Filter);
    run(&mut h, 60);
    let (v, free) = (h.linear_velocity(b)?, h.linear_velocity(twin)?);
    let (w, w_free) = (h.angular_velocity(b)?, h.angular_velocity(twin)?);
    println!(
        "filter joint: body {:.4}, free twin {:.4} after 1 s of fall",
        v.y, free.y
    );
    assert!(v.y < -1.0, "the body did not fall: {}", v.y);
    assert_eq!(v, free, "the filter joint changed the linear velocity");
    assert_eq!(w, w_free, "the filter joint changed the angular velocity");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Limits

fn limit_report(what: &str, excess: f32, bar: f32) {
    println!("{what}: worst {excess:.3e} past the limit");
    assert!(excess < bar, "{what}: {excess} past the limit");
}

#[test]
fn revolute_limit_holds() -> R {
    let (mut h, a, b) = pendulum()?;
    let def = RevoluteJointDef {
        base: pivot(),
        enable_limit: true,
        lower_angle: -0.5,
        upper_angle: 0.5,
        ..RevoluteJointDef::default()
    };
    let j = h.create_revolute_joint(a, b, &def)?;
    let mut worst = 0.0f32;
    for _ in 0..300 {
        h.step(DT, MATH);
        let angle = h.joint_angle(j, MATH)?;
        worst = det_max(worst, det_max(angle - 0.5, -0.5 - angle));
    }
    limit_report("revolute", worst, 1.0 * DEG);
    Ok(())
}

#[test]
fn spherical_cone_and_twist_limits_hold() -> R {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        angular_velocity: Vec3::new(8.0, 0.0, 0.0),
        ..HarnessBodyDef::solid_box(Vec3::new(0.5, 0.0, 0.0), Vec3::new(0.5, 0.05, 0.05), 1.0)
    })?;
    // A 1 m rod along +x, frame z along +x: the cone opens about the arm and the twist is the spin about it.
    let h45 = FRAC_1_SQRT_2;
    let z_along_x = Quaternion::new(Vec3::new(0.0, h45, 0.0), h45);
    let def = SphericalJointDef {
        base: JointDef {
            local_frame_a: frame_q(Vec3::ZERO, z_along_x),
            local_frame_b: frame_q(Vec3::new(-0.5, 0.0, 0.0), z_along_x),
            ..JointDef::default()
        },
        enable_cone_limit: true,
        cone_angle: 0.4,
        enable_twist_limit: true,
        lower_twist_angle: -0.3,
        upper_twist_angle: 0.3,
        ..SphericalJointDef::default()
    };
    let j = h.create_spherical_joint(a, b, &def)?;
    let (mut swing_worst, mut twist_worst) = (0.0f32, 0.0f32);
    for _ in 0..300 {
        h.step(DT, MATH);
        let (swing, twist) = h.joint_swing_twist(j, MATH)?;
        swing_worst = det_max(swing_worst, swing - 0.4);
        twist_worst = det_max(twist_worst, det_max(twist - 0.3, -0.3 - twist));
    }
    limit_report("spherical cone", swing_worst, 1.0 * DEG);
    limit_report("spherical twist", twist_worst, 1.0 * DEG);
    Ok(())
}

/// Body B hanging below a static body on a frame whose x axis points down.
fn hanging_slider() -> Result<(JointHarness, HarnessBodyId, HarnessBodyId, JointDef), JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::ZERO))?;
    let def = JointDef {
        local_frame_a: frame_q(Vec3::ZERO, x_down()),
        local_frame_b: frame_q(Vec3::ZERO, x_down()),
        ..JointDef::default()
    };
    Ok((h, a, b, def))
}

fn translation(h: &JointHarness, j: JointId) -> Result<f32, JointError> {
    let axis = h.joint_frames(j)?.0.q.rotate(Vec3::X);
    Ok(h.joint_separation(j)?.dot(axis))
}

#[test]
fn prismatic_limit_holds() -> R {
    let (mut h, a, b, base) = hanging_slider()?;
    let def = PrismaticJointDef {
        base,
        enable_limit: true,
        lower_translation: -0.2,
        upper_translation: 0.5,
        ..PrismaticJointDef::default()
    };
    let j = h.create_prismatic_joint(a, b, &def)?;
    let mut worst = 0.0f32;
    for _ in 0..300 {
        h.step(DT, MATH);
        worst = det_max(worst, translation(&h, j)? - 0.5);
    }
    limit_report("prismatic", worst, 1.0e-3);
    Ok(())
}

#[test]
fn wheel_suspension_limit_holds() -> R {
    let (mut h, a, b, base) = hanging_slider()?;
    let def = WheelJointDef {
        base,
        enable_suspension_spring: false,
        enable_suspension_limit: true,
        lower_suspension_limit: -0.2,
        upper_suspension_limit: 0.3,
        ..WheelJointDef::default()
    };
    let j = h.create_wheel_joint(a, b, &def)?;
    let mut worst = 0.0f32;
    for _ in 0..300 {
        h.step(DT, MATH);
        worst = det_max(worst, translation(&h, j)? - 0.3);
    }
    limit_report("wheel suspension", worst, 1.0e-3);
    Ok(())
}

#[test]
fn wheel_steering_limit_holds() -> R {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::ZERO))?;
    let def = WheelJointDef {
        enable_steering: true,
        steering_hertz: 5.0,
        steering_damping_ratio: 0.7,
        target_steering_angle: 1.0,
        max_steering_torque: 100.0,
        enable_steering_limit: true,
        lower_steering_limit: -0.3,
        upper_steering_limit: 0.3,
        ..WheelJointDef::default()
    };
    let j = h.create_wheel_joint(a, b, &def)?;
    let mut worst = 0.0f32;
    let mut last = 0.0f32;
    for _ in 0..300 {
        h.step(DT, MATH);
        let (fa, fb) = h.joint_frames(j)?;
        let (ma, mb) = (fa.q.to_matrix(), fb.q.to_matrix());
        let angle = DetMath::atan2(MATH, -mb.cz.dot(ma.cy), mb.cz.dot(ma.cz));
        worst = det_max(worst, det_max(angle - 0.3, -0.3 - angle));
        last = angle;
    }
    println!("wheel steering: angle {last:.4} against a 0.3 limit");
    assert!(last > 0.29, "the steering spring did not reach its limit: {last}");
    limit_report("wheel steering", worst, 1.0 * DEG);
    Ok(())
}

#[test]
fn distance_limits_hold() -> R {
    let (mut h, a, b) = pendulum()?;
    let def = DistanceJointDef {
        base: base(Vec3::ZERO, Vec3::ZERO),
        length: 1.0,
        enable_spring: true,
        hertz: 0.0,
        enable_limit: true,
        min_length: 0.5,
        max_length: 1.2,
        ..DistanceJointDef::default()
    };
    let j = h.create_distance_joint(a, b, &def)?;
    let mut worst = 0.0f32;
    for _ in 0..300 {
        h.step(DT, MATH);
        let len = h.joint_separation(j)?.length();
        worst = det_max(worst, det_max(len - 1.2, 0.5 - len));
    }
    limit_report("distance", worst, 1.0e-3);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Motors

/// A free box at the origin joined to a static body at the origin, without gravity.
fn free_pair() -> Result<(JointHarness, HarnessBodyId, HarnessBodyId), JointError> {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::ZERO))?;
    Ok((h, a, b))
}

fn speed_report(what: &str, got: f32, want: f32) {
    let err = (got - want).abs() / want.abs();
    println!("{what}: motor speed {got:.5} for {want} ({:.3} %)", 100.0 * err);
    assert!(err < 0.01, "{what}: {got} vs {want}");
}

#[test]
fn revolute_motor_reaches_its_speed() -> R {
    let (mut h, a, b) = free_pair()?;
    let def = RevoluteJointDef {
        enable_motor: true,
        motor_speed: 3.0,
        max_motor_torque: 50.0,
        ..RevoluteJointDef::default()
    };
    h.create_revolute_joint(a, b, &def)?;
    run(&mut h, 60);
    speed_report("revolute", h.angular_velocity(b)?.z, 3.0);
    Ok(())
}

#[test]
fn spherical_motor_reaches_its_velocity() -> R {
    let (mut h, a, b) = free_pair()?;
    let target = Vec3::new(1.0, -2.0, 0.5);
    let def = SphericalJointDef {
        enable_motor: true,
        motor_velocity: target,
        max_motor_torque: 50.0,
        ..SphericalJointDef::default()
    };
    h.create_spherical_joint(a, b, &def)?;
    run(&mut h, 60);
    let w = h.angular_velocity(b)?;
    speed_report("spherical", w.dot(target.normalize()), target.length());
    assert!(
        (w - target).length() < 0.01 * target.length(),
        "spherical motor {w:?}"
    );
    Ok(())
}

#[test]
fn prismatic_motor_reaches_its_speed() -> R {
    let (mut h, a, b) = free_pair()?;
    let def = PrismaticJointDef {
        enable_motor: true,
        motor_speed: 2.0,
        max_motor_force: 100.0,
        ..PrismaticJointDef::default()
    };
    h.create_prismatic_joint(a, b, &def)?;
    run(&mut h, 60);
    speed_report("prismatic", h.linear_velocity(b)?.x, 2.0);
    Ok(())
}

#[test]
fn distance_motor_reaches_its_speed() -> R {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::new(1.0, 0.0, 0.0)))?;
    let def = DistanceJointDef {
        length: 1.0,
        enable_spring: true,
        hertz: 0.0,
        enable_motor: true,
        motor_speed: 0.5,
        max_motor_force: 100.0,
        ..DistanceJointDef::default()
    };
    h.create_distance_joint(a, b, &def)?;
    run(&mut h, 60);
    speed_report("distance", h.linear_velocity(b)?.x, 0.5);
    Ok(())
}

#[test]
fn wheel_spin_motor_reaches_its_speed() -> R {
    let (mut h, a, b) = free_pair()?;
    let def = WheelJointDef {
        enable_spin_motor: true,
        spin_speed: 10.0,
        max_spin_torque: 50.0,
        ..WheelJointDef::default()
    };
    h.create_wheel_joint(a, b, &def)?;
    run(&mut h, 60);
    speed_report("wheel spin", h.angular_velocity(b)?.z, 10.0);
    Ok(())
}

#[test]
fn motor_joint_reaches_its_velocities() -> R {
    let (mut h, a, b) = free_pair()?;
    let def = MotorJointDef {
        linear_velocity: Vec3::new(1.0, 0.0, 0.0),
        max_velocity_force: 100.0,
        angular_velocity: Vec3::new(0.0, 0.0, 2.0),
        max_velocity_torque: 100.0,
        ..MotorJointDef::default()
    };
    h.create_motor_joint(a, b, &def)?;
    run(&mut h, 60);
    speed_report("motor joint linear", h.linear_velocity(b)?.x, 1.0);
    speed_report("motor joint angular", h.angular_velocity(b)?.z, 2.0);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Springs

const SPRING_HZ: f32 = 2.0;

/// Sample `signal` for 600 steps and return the oscillation frequency.
fn spring_frequency(
    h: &mut JointHarness,
    signal: impl Fn(&JointHarness) -> Result<f32, JointError>,
) -> Result<f32, JointError> {
    let mut samples = Vec::with_capacity(600);
    for _ in 0..600 {
        h.step(DT, MATH);
        samples.push(signal(h)?);
    }
    Ok(frequency(&samples, DT))
}

fn kicked_pair(v: Vec3, w: Vec3) -> Result<(JointHarness, HarnessBodyId, HarnessBodyId), JointError> {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        linear_velocity: v,
        angular_velocity: w,
        ..small_box(Vec3::ZERO)
    })?;
    Ok((h, a, b))
}

#[test]
fn revolute_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::ZERO, Vec3::new(0.0, 0.0, 1.0))?;
    let def = RevoluteJointDef {
        enable_spring: true,
        hertz: SPRING_HZ,
        damping_ratio: 0.0,
        ..RevoluteJointDef::default()
    };
    let j = h.create_revolute_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| h.joint_angle(j, MATH))?;
    assert_hz(f, SPRING_HZ, "revolute");
    Ok(())
}

#[test]
fn spherical_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::ZERO, Vec3::new(0.0, 0.0, 1.0))?;
    let def = SphericalJointDef {
        enable_spring: true,
        hertz: SPRING_HZ,
        damping_ratio: 0.0,
        ..SphericalJointDef::default()
    };
    let j = h.create_spherical_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| Ok(h.joint_relative_rotation(j)?.v.z))?;
    assert_hz(f, SPRING_HZ, "spherical");
    Ok(())
}

#[test]
fn prismatic_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO)?;
    let def = PrismaticJointDef {
        enable_spring: true,
        hertz: SPRING_HZ,
        damping_ratio: 0.0,
        ..PrismaticJointDef::default()
    };
    let j = h.create_prismatic_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| translation(h, j))?;
    assert_hz(f, SPRING_HZ, "prismatic");
    Ok(())
}

#[test]
fn distance_spring_frequency() -> R {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        linear_velocity: Vec3::new(1.0, 0.0, 0.0),
        ..small_box(Vec3::new(1.0, 0.0, 0.0))
    })?;
    let def = DistanceJointDef {
        length: 1.0,
        enable_spring: true,
        hertz: SPRING_HZ,
        damping_ratio: 0.0,
        ..DistanceJointDef::default()
    };
    let j = h.create_distance_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| Ok(h.joint_separation(j)?.length() - 1.0))?;
    assert_hz(f, SPRING_HZ, "distance");
    Ok(())
}

#[test]
fn wheel_suspension_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO)?;
    let def = WheelJointDef {
        suspension_hertz: SPRING_HZ,
        suspension_damping_ratio: 0.0,
        ..WheelJointDef::default()
    };
    let j = h.create_wheel_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| translation(h, j))?;
    assert_hz(f, SPRING_HZ, "wheel suspension");
    Ok(())
}

#[test]
fn weld_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::new(0.0, 1.0, 0.0), Vec3::ZERO)?;
    let def = WeldJointDef {
        linear_hertz: SPRING_HZ,
        angular_hertz: SPRING_HZ,
        ..WeldJointDef::default()
    };
    let j = h.create_weld_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| Ok(h.joint_separation(j)?.y))?;
    assert_hz(f, SPRING_HZ, "weld");
    Ok(())
}

#[test]
fn motor_joint_spring_frequency() -> R {
    let (mut h, a, b) = kicked_pair(Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO)?;
    let def = MotorJointDef {
        linear_hertz: SPRING_HZ,
        linear_damping_ratio: 0.0,
        max_spring_force: 1.0e6,
        ..MotorJointDef::default()
    };
    let j = h.create_motor_joint(a, b, &def)?;
    let f = spring_frequency(&mut h, |h| Ok(h.joint_separation(j)?.x))?;
    assert_hz(f, SPRING_HZ, "motor joint");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Ragdoll

/// One bone of the ragdoll: reference pose, main capsule, joint to its parent.
struct Bone {
    parent: usize,
    position: [f32; 3],
    rotation: [f32; 4],
    capsule: ([f32; 3], [f32; 3], f32),
    spherical: bool,
    frame_a: ([f32; 3], [f32; 4]),
    frame_b: [f32; 4],
    swing: f32,
    twist: f32,
    friction: f32,
}

const NO_PARENT: usize = usize::MAX;

#[rustfmt::skip]
const BONES: [Bone; 12] = [
    // pelvis
    Bone { parent: NO_PARENT, position: [0.0, 0.996219, -0.023868], rotation: [1.0, 0.0, 0.0, 0.0],
        capsule: ([0.04, 0.000001, 0.0], [-0.04, -0.000001, 0.0], 0.15), spherical: false,
        frame_a: ([0.0; 3], [0.0, 0.0, 0.0, 1.0]), frame_b: [0.0, 0.0, 0.0, 1.0], swing: 0.0, twist: 0.0, friction: 1.0 },
    // spine_01
    Bone { parent: 0, position: [0.0, 1.017288, -0.024882], rotation: [1.0, 0.0, 0.0, 0.0],
        capsule: ([0.029876, -0.146581, 0.00626], [-0.029876, -0.146574, 0.00626], 0.145663), spherical: true,
        frame_a: ([0.0, -0.021069, 0.001014], [-0.642737, 0.0, 0.0, -0.766087]), frame_b: [-FRAC_1_SQRT_2, 0.0, 0.0, -FRAC_1_SQRT_2],
        swing: 35.0, twist: 17.5, friction: 1.0 },
    // spine_03
    Bone { parent: 1, position: [0.0, 1.267766, -0.02232], rotation: [1.0, 0.0, 0.0, 0.0],
        capsule: ([0.063996, -0.117434, -0.040199], [-0.063996, -0.117432, -0.040199], 0.165004), spherical: true,
        frame_a: ([0.0, -0.250478, -0.002562], [-0.642766, 0.0, 0.0, -0.766063]), frame_b: [-FRAC_1_SQRT_2, 0.0, 0.0, -FRAC_1_SQRT_2],
        swing: 35.0, twist: 17.5, friction: 1.0 },
    // neck
    Bone { parent: 2, position: [0.0, 1.498783, 0.024462], rotation: [0.987879, 0.0, 0.0, 0.155228],
        capsule: ([0.0, -0.21234, 0.0], [0.0, -0.08734, 0.0], 0.11), spherical: true,
        frame_a: ([0.0, -0.231017, -0.046781], [-0.516157, -0.000002, 0.000003, -0.856494]),
        frame_b: [-0.707108, -0.000002, 0.000002, -FRAC_1_SQRT_2], swing: 30.0, twist: 17.5, friction: 1.0 },
    // thigh_l
    Bone { parent: 0, position: [0.092175, 0.971562, -0.011177], rotation: [0.471412, 0.52951, -0.499888, -0.497495],
        capsule: ([-0.047269, 0.000001, 0.0], [-0.379769, 0.000005, 0.0], 0.091539), spherical: true,
        frame_a: ([0.092175, 0.024656, -0.012691], [-0.460186, -0.365368, -0.637662, 0.498118]),
        frame_b: [-0.499997, -0.500003, 0.500002, 0.499998], swing: 30.0, twist: 10.0, friction: 1.0 },
    // calf_l
    Bone { parent: 4, position: [0.11872, 0.534541, -0.035362], rotation: [0.521188, 0.480597, -0.54638, -0.445935],
        capsule: ([-0.445, 0.000001, 0.0], [0.005, -0.000001, 0.0], 0.08), spherical: false,
        frame_a: ([-0.438494, -0.000175, 0.0], [0.344866, -0.938652, 0.000002, -0.000008]),
        frame_b: [-0.008182, -0.999967, 0.000001, -0.000007], swing: 0.0, twist: 30.0, friction: 1.0 },
    // thigh_r
    Bone { parent: 0, position: [-0.092175, 0.971562, -0.011177], rotation: [-0.497495, 0.499888, 0.52951, -0.471412],
        capsule: ([0.047269, -0.000001, 0.0], [0.379769, -0.000005, 0.0], 0.092587), spherical: true,
        frame_a: ([-0.092175, 0.024656, -0.012691], [0.380666, 0.491846, 0.488644, -0.611889]),
        frame_b: [-0.500002, 0.499998, -0.499998, 0.500002], swing: 30.0, twist: 10.0, friction: 1.0 },
    // calf_r
    Bone { parent: 6, position: [-0.11872, 0.534541, -0.035362], rotation: [-0.445935, 0.54638, 0.480597, -0.521188],
        capsule: ([0.445, -0.000002, 0.000003], [-0.005, 0.0, 0.000003], 0.08), spherical: false,
        frame_a: ([0.438494, 0.000175, 0.0], [0.000007, 0.000005, -0.34486, -0.938654]),
        frame_b: [0.000006, 0.000005, 0.008188, -0.999966], swing: 0.0, twist: 30.0, friction: 1.0 },
    // upper_arm_l
    Bone { parent: 2, position: [0.185817, 1.44363, 0.031306], rotation: [0.56022, -0.307179, 0.366233, -0.676512],
        capsule: ([0.296038, 0.004386, -0.000794], [-0.016086, 0.004384, -0.016127], 0.065), spherical: true,
        frame_a: ([0.185817, -0.175865, -0.053625], [-0.559466, -0.213784, -0.670199, 0.438323]),
        frame_b: [-0.500953, -0.502617, -0.509318, -0.486844], swing: 45.0, twist: 20.0, friction: 0.8 },
    // lower_arm_l
    Bone { parent: 8, position: [0.347683, 1.193455, 0.029378], rotation: [0.406736, -0.493012, 0.089135, -0.763911],
        capsule: ([0.312329, -0.008256, -0.016454], [0.033153, 0.008259, -0.002741], 0.06), spherical: false,
        frame_a: ([0.297979, 0.000361, 0.0], [0.916726, 0.399352, 0.000839, -0.011456]),
        frame_b: [0.999922, -0.003857, 0.004659, -0.010908], swing: 0.0, twist: 35.0, friction: 0.06 },
    // upper_arm_r
    Bone { parent: 2, position: [-0.185817, 1.44363, 0.031306], rotation: [0.676512, 0.366233, 0.307179, 0.56022],
        capsule: ([-0.300237, -0.000001, -0.000319], [0.011887, 0.000001, 0.015013], 0.065), spherical: true,
        frame_a: ([-0.185817, -0.175865, -0.053625], [0.213793, 0.559449, 0.438334, -0.670204]),
        frame_b: [-0.509319, 0.486843, 0.500954, -0.502617], swing: 45.0, twist: 20.0, friction: 0.8 },
    // lower_arm_r
    Bone { parent: 10, position: [-0.347683, 1.193455, 0.029378], rotation: [0.763911, 0.089135, 0.493012, 0.406736],
        capsule: ([-0.312649, -0.000003, 0.016471], [-0.032986, 0.0, 0.002732], 0.06), spherical: false,
        frame_a: ([-0.297979, -0.000361, 0.0], [-0.405444, 0.914059, 0.010541, 0.000852]),
        frame_b: [-0.002794, 0.999936, 0.010042, 0.004364], swing: 0.0, twist: 35.0, friction: 0.06 },
];

fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

fn quat(a: [f32; 4]) -> Quaternion {
    Quaternion::new(Vec3::new(a[0], a[1], a[2]), a[3]).normalize()
}

/// Mass properties of a solid capsule (density 1000 kg/m^3): mass, local center and inertia about it.
fn capsule_mass(c1: Vec3, c2: Vec3, r: f32) -> (f32, Vec3, crate::linalg::Mat3) {
    use crate::linalg::Mat3;
    const DENSITY: f32 = 1000.0;
    let d = c2 - c1;
    let len = d.length();
    let axis = if len > 0.0 { d.scale(1.0 / len) } else { Vec3::X };
    let cyl = DENSITY * PI * r * r * len;
    let sph = DENSITY * (4.0 / 3.0) * PI * r * r * r;
    let mass = cyl + sph;
    let axial = cyl * 0.5 * r * r + sph * 0.4 * r * r;
    let perp =
        cyl * (len * len / 12.0 + 0.25 * r * r) + sph * (0.4 * r * r + 0.25 * len * len + 0.375 * len * r);
    // I = perp * 1 + (axial - perp) * axis axis^T
    let k = axial - perp;
    let col = |e: f32, i: Vec3| axis.scale(k * e) + i.scale(perp);
    let inertia = Mat3 {
        cx: col(axis.x, Vec3::X),
        cy: col(axis.y, Vec3::Y),
        cz: col(axis.z, Vec3::Z),
    };
    (mass, (c1 + c2).scale(0.5), inertia)
}

struct Ragdoll {
    h: JointHarness,
    bodies: Vec<HarnessBodyId>,
    joints: Vec<(JointId, usize)>,
}

fn ragdoll(friction_torque: f32, substeps: u32, hertz: f32) -> Result<Ragdoll, JointError> {
    let mut h = JointHarness::new(GRAVITY, substeps, Mode::Strict);
    let mut bodies = Vec::new();
    for bone in &BONES {
        let (mass, local_center, inertia) =
            capsule_mass(v3(bone.capsule.0), v3(bone.capsule.1), bone.capsule.2);
        bodies.push(h.create_body(&HarnessBodyDef {
            position: v3(bone.position).add_y(2.0),
            rotation: quat(bone.rotation),
            mass,
            local_center,
            inertia,
            ..HarnessBodyDef::default()
        })?);
    }
    let mut joints = Vec::new();
    for (i, bone) in BONES.iter().enumerate().skip(1) {
        let base = JointDef {
            local_frame_a: frame_q(v3(bone.frame_a.0), quat(bone.frame_a.1)),
            local_frame_b: frame_q(Vec3::ZERO, quat(bone.frame_b)),
            constraint_hertz: hertz,
            ..JointDef::default()
        };
        let (a, b) = (bodies[bone.parent], bodies[i]);
        let id = if bone.spherical {
            h.create_spherical_joint(
                a,
                b,
                &SphericalJointDef {
                    base,
                    enable_cone_limit: true,
                    cone_angle: bone.swing * DEG,
                    enable_twist_limit: true,
                    lower_twist_angle: -bone.twist * DEG,
                    upper_twist_angle: bone.twist * DEG,
                    enable_motor: true,
                    max_motor_torque: bone.friction * friction_torque,
                    ..SphericalJointDef::default()
                },
            )?
        } else {
            h.create_revolute_joint(
                a,
                b,
                &RevoluteJointDef {
                    base,
                    enable_limit: true,
                    lower_angle: -bone.twist * DEG,
                    upper_angle: bone.twist * DEG,
                    enable_motor: true,
                    max_motor_torque: bone.friction * friction_torque,
                    ..RevoluteJointDef::default()
                },
            )?
        };
        joints.push((id, i));
    }
    for (a, b) in [(4, 6), (3, 8), (3, 10)] {
        h.create_filter_joint(bodies[a], bodies[b], &JointDef::default())?;
    }
    Ok(Ragdoll { h, bodies, joints })
}

impl Ragdoll {
    /// Worst angle past a limit and worst anchor separation over the joints.
    fn errors(&self) -> Result<(f32, f32), JointError> {
        let (mut angle, mut gap) = (0.0f32, 0.0f32);
        for &(j, bone) in &self.joints {
            let b = &BONES[bone];
            let lim = b.twist * DEG;
            let excess = if b.spherical {
                let (swing, twist) = self.h.joint_swing_twist(j, MATH)?;
                det_max(swing - b.swing * DEG, det_max(twist - lim, -lim - twist))
            } else {
                let a = self.h.joint_angle(j, MATH)?;
                det_max(a - lim, -lim - a)
            };
            angle = det_max(angle, excess);
            gap = det_max(gap, self.h.joint_separation(j)?.length());
        }
        Ok((angle, gap))
    }
}

trait AddY {
    fn add_y(self, y: f32) -> Self;
}

impl AddY for Vec3 {
    fn add_y(self, y: f32) -> Self {
        Vec3::new(self.x, self.y + y, self.z)
    }
}

/// Worst angle past a limit and worst separation after the ragdoll hit: over the whole run, and
/// from 0.25 s after the hit on.
struct RagdollHit {
    angle: f32,
    gap: f32,
    late_angle: f32,
    late_gap: f32,
}

fn ragdoll_hit(substeps: u32, hertz: f32) -> Result<RagdollHit, JointError> {
    let mut r = ragdoll(5.0, substeps, hertz)?;
    let (rest_angle, rest_gap) = r.errors()?;
    assert!(
        rest_angle < 1.0e-4 && rest_gap < 1.0e-4,
        "the reference pose violates a joint: {rest_angle} {rest_gap}"
    );
    run(&mut r.h, 30);
    // Hit the left forearm sideways and the pelvis forward at 50 m/s.
    r.h.set_linear_velocity(r.bodies[9], Vec3::new(50.0, 0.0, 0.0))?;
    r.h.set_linear_velocity(r.bodies[0], Vec3::new(0.0, 0.0, 50.0))?;
    let mut hit = RagdollHit {
        angle: 0.0,
        gap: 0.0,
        late_angle: 0.0,
        late_gap: 0.0,
    };
    for step in 0..240 {
        r.h.step(DT, MATH);
        let (angle, gap) = r.errors()?;
        hit.angle = det_max(hit.angle, angle);
        hit.gap = det_max(hit.gap, gap);
        if step >= 15 {
            hit.late_angle = det_max(hit.late_angle, angle);
            hit.late_gap = det_max(hit.late_gap, gap);
        }
    }
    println!(
        "ragdoll hit at 50 m/s, {substeps} substeps, {hertz} Hz: worst {:.3} deg past a limit, \
         worst separation {:.4} m; from 0.25 s on {:.3} deg, {:.4} m",
        hit.angle / DEG,
        hit.gap,
        hit.late_angle / DEG,
        hit.late_gap
    );
    Ok(hit)
}

#[test]
fn ragdoll_holds_limits_after_a_hit() -> R {
    let mut first = None;
    for (substeps, hertz) in HIT_SWEEP {
        let hit = ragdoll_hit(substeps, hertz)?;
        first.get_or_insert(hit);
    }
    let hit = first.ok_or(JointError::InvalidJoint)?;
    // Regression bounds at default 4/60 (measured: peak 16.379 deg, 0.1570 m; late 2.570 deg, 0.0050 m).
    assert!(hit.angle < 18.0 * DEG, "{} deg past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.17, "{} m separation", hit.gap);
    assert!(
        hit.late_angle < 2.9 * DEG,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < 0.006, "{} m late separation", hit.late_gap);
    Ok(())
}

#[test]
fn ragdoll_meets_the_hit_bar() -> R {
    let p = JointProfile::JOINT_HEAVY;
    let hit = ragdoll_hit(p.substeps, p.constraint_hertz)?;
    // Late-window acceptance bar at 6/90 (measured: 0.629 deg, 0.0013 m).
    assert!(
        hit.late_angle < HIT_BAR_ANGLE,
        "{} deg late past a limit",
        hit.late_angle / DEG
    );
    assert!(hit.late_gap < HIT_BAR_GAP, "{} m late separation", hit.late_gap);
    // Hit-step peak regression bounds at 6/90 (measured: 6.863 deg, 0.1286 m).
    assert!(hit.angle < 7.6 * DEG, "{} deg peak past a limit", hit.angle / DEG);
    assert!(hit.gap < 0.145, "{} m peak separation", hit.gap);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Thresholds and events

#[test]
fn threshold_events_once_per_step_in_id_order() -> R {
    for (threshold, want) in [
        (35.0, vec![]),
        (25.0, vec![0]),
        (15.0, vec![0, 1]),
        (5.0, vec![0, 1, 2]),
    ] {
        let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
        let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let mut prev = anchor;
        for i in 0..3 {
            let b = h.create_body(&small_box(Vec3::new(0.0, -(i as f32) - 1.0, 0.0)))?;
            // Each joint sits half way between two bodies one meter apart.
            let def = SphericalJointDef {
                base: JointDef {
                    force_threshold: threshold,
                    user_data: 100 + i as u64,
                    ..base(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0))
                },
                ..SphericalJointDef::default()
            };
            h.create_spherical_joint(prev, b, &def)?;
            prev = b;
        }
        run(&mut h, 60);
        for _ in 0..60 {
            h.step(DT, MATH);
            let got: Vec<i32> = h.joint_events().iter().map(|e| e.joint_id.0).collect();
            assert_eq!(got, want, "threshold {threshold} N");
            for e in h.joint_events() {
                assert_eq!(e.user_data, 100 + e.joint_id.0 as u64);
            }
        }
        let forces: Vec<f32> = (0..3)
            .map(|i| h.joint_reaction(JointId(i), DT).map(|r| r.0))
            .collect::<Result<_, _>>()?;
        println!("threshold {threshold} N: events {want:?}, forces {forces:?}");
    }
    Ok(())
}

#[test]
fn reaction_impulses_match_reaction_magnitudes() -> Result<(), JointError> {
    // A hanging spherical chain: every joint carries the weight below it, so the linear impulse
    // points up and its length times the substep rate is the reported reaction force.
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let mut prev = anchor;
    for i in 0..3 {
        let b = h.create_body(&small_box(Vec3::new(0.0, -(i as f32) - 1.0, 0.0)))?;
        let def = SphericalJointDef {
            base: base(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0)),
            ..SphericalJointDef::default()
        };
        h.create_spherical_joint(prev, b, &def)?;
        prev = b;
    }
    run(&mut h, 120);
    let inv_h = 4.0 / DT;
    for i in 0..3 {
        let id = JointId(i);
        let (force, torque) = h.joint_reaction(id, DT)?;
        let (linear, angular) = h.joint_reaction_impulses(id, Vec3::ZERO)?;
        assert!(force > 0.0, "joint {i} carries the chain");
        assert!(((linear.length() * inv_h) - force).abs() <= 1.0e-3 * det_max(force, 1.0));
        assert!(((angular.length() * inv_h) - torque).abs() <= 1.0e-3 * det_max(torque, 1.0));
        assert!(
            linear.y.abs() > linear.x.abs() + linear.z.abs(),
            "joint {i}: {linear:?} is vertical"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Framework

#[test]
fn joint_profile_presets_apply_to_joint_def() {
    assert_eq!(JointProfile::default(), JointProfile::DEFAULT);
    let default_def = JointDef::default();
    assert_eq!(
        default_def.constraint_hertz,
        JointProfile::DEFAULT.constraint_hertz
    );
    assert_eq!(
        default_def.constraint_damping_ratio,
        JointProfile::DEFAULT.constraint_damping_ratio
    );
    let heavy = JointProfile::JOINT_HEAVY.apply_to(default_def);
    assert_eq!(heavy.constraint_hertz, JointProfile::JOINT_HEAVY.constraint_hertz);
    assert_eq!(
        heavy.constraint_damping_ratio,
        JointProfile::JOINT_HEAVY.constraint_damping_ratio
    );
    assert_eq!(heavy.collide_connected, default_def.collide_connected);
}

#[test]
fn non_unit_quaternions_are_refused() -> R {
    let (mut h, a, b) = free_pair()?;
    let norm_two = Quaternion::new(Vec3::new(0.0, 0.0, 0.347_296_36), 1.969_615_5);
    let zero_q = Quaternion::new(Vec3::ZERO, 0.0);

    let bad_frame_a = RevoluteJointDef {
        base: JointDef {
            local_frame_a: frame_q(Vec3::ZERO, norm_two),
            ..JointDef::default()
        },
        ..RevoluteJointDef::default()
    };
    assert_eq!(
        h.create_revolute_joint(a, b, &bad_frame_a),
        Err(JointError::InvalidDef)
    );

    let bad_frame_b = RevoluteJointDef {
        base: JointDef {
            local_frame_b: frame_q(Vec3::ZERO, norm_two),
            ..JointDef::default()
        },
        ..RevoluteJointDef::default()
    };
    assert_eq!(
        h.create_revolute_joint(a, b, &bad_frame_b),
        Err(JointError::InvalidDef)
    );

    let bad_zero_frame = RevoluteJointDef {
        base: JointDef {
            local_frame_a: frame_q(Vec3::ZERO, zero_q),
            ..JointDef::default()
        },
        ..RevoluteJointDef::default()
    };
    assert_eq!(
        h.create_revolute_joint(a, b, &bad_zero_frame),
        Err(JointError::InvalidDef)
    );

    let bad_target = SphericalJointDef {
        target_rotation: norm_two,
        ..SphericalJointDef::default()
    };
    assert_eq!(
        h.create_spherical_joint(a, b, &bad_target),
        Err(JointError::InvalidDef)
    );
    Ok(())
}

#[test]
fn ids_are_reused_and_bad_input_is_refused() -> R {
    let (mut h, a, b) = free_pair()?;
    assert_eq!(
        h.create_revolute_joint(a, a, &RevoluteJointDef::default()),
        Err(JointError::SameBody)
    );
    assert_eq!(
        h.create_revolute_joint(a, HarnessBodyId(9), &RevoluteJointDef::default()),
        Err(JointError::InvalidBody)
    );
    let bad = RevoluteJointDef {
        lower_angle: 1.0,
        upper_angle: f32::NAN,
        ..RevoluteJointDef::default()
    };
    assert_eq!(h.create_revolute_joint(a, b, &bad), Err(JointError::InvalidDef));
    let bad_base = WeldJointDef {
        base: JointDef {
            constraint_hertz: -1.0,
            ..JointDef::default()
        },
        ..WeldJointDef::default()
    };
    assert_eq!(h.create_weld_joint(a, b, &bad_base), Err(JointError::InvalidDef));
    let j0 = h.create_revolute_joint(a, b, &RevoluteJointDef::default())?;
    let j1 = h.create_weld_joint(a, b, &WeldJointDef::default())?;
    assert_eq!((j0, j1), (JointId(0), JointId(1)));
    h.destroy_joint(j0)?;
    assert_eq!(h.destroy_joint(j0), Err(JointError::InvalidJoint));
    let j2 = h.create_distance_joint(a, b, &DistanceJointDef::default())?;
    assert_eq!(j2, JointId(0));
    assert_eq!(h.joint_type(j2)?, JointType::Distance);
    Ok(())
}

#[test]
fn coloring_puts_shared_bodies_in_different_colors_and_overflows() -> R {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let hub = h.create_body(&small_box(Vec3::ZERO))?;
    let mut ids = Vec::new();
    for i in 0..30 {
        let b = h.create_body(&small_box(Vec3::new(i as f32, 1.0, 0.0)))?;
        ids.push(h.create_spherical_joint(hub, b, &SphericalJointDef::default())?);
    }
    let colors: Vec<Option<usize>> = ids.iter().map(|&j| h.joint_color(j)).collect::<Result<_, _>>()?;
    for (k, c) in colors.iter().enumerate() {
        let c = c.ok_or(JointError::InvalidJoint)?;
        if c != crate::constants::OVERFLOW_INDEX {
            assert!(
                colors[..k].iter().all(|o| *o != Some(c)),
                "two joints on the hub share color {c}"
            );
        }
    }
    assert!(
        colors.contains(&Some(crate::constants::OVERFLOW_INDEX)),
        "30 joints on one body must overflow"
    );
    run(&mut h, 10);
    h.set_joint_enabled(ids[0], false)?;
    assert_eq!(h.joint_color(ids[0])?, None);
    h.set_joint_enabled(ids[0], true)?;
    assert!(h.joint_color(ids[0])?.is_some());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Falling hinges: determinism golden, Fast against Strict, save and restore

/// Four free chains of six boxes joined by limited revolute joints, dropped with a spin.
///
/// A joint-only variant of Box3D's "falling hinges" sample: there are no shapes, so the chains tumble
/// under gravity without landing. Every third joint has a motor with friction, every fourth a spring.
fn falling_hinges(mode: Mode) -> Result<JointHarness, JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, mode);
    let half = Vec3::new(0.25, 0.05, 0.1);
    let mut joint_index = 0;
    for chain in 0..4 {
        let x0 = 2.0 * chain as f32;
        let (s, c) = DetMath::sin_cos(MATH, 0.3 * chain as f32 + 0.1);
        let tilt = Quaternion::new(Vec3::new(0.0, 0.0, s), c).normalize();
        let mut prev = None;
        for link in 0..6 {
            let local = Vec3::new(0.5 * link as f32, 0.0, 0.0);
            let p = Vec3::new(x0, 5.0 + chain as f32, 0.0) + tilt.rotate(local);
            let def = HarnessBodyDef {
                rotation: tilt,
                angular_velocity: Vec3::new(0.2 * chain as f32, 0.0, 1.0 - 0.3 * link as f32),
                linear_velocity: Vec3::new(0.0, 0.0, 0.1 * link as f32),
                ..HarnessBodyDef::solid_box(p, half, 1.0 + 0.25 * link as f32)
            };
            let b = h.create_body(&def)?;
            if let Some(a) = prev {
                let def = RevoluteJointDef {
                    base: base(Vec3::new(0.25, 0.0, 0.0), Vec3::new(-0.25, 0.0, 0.0)),
                    enable_limit: true,
                    lower_angle: -0.25 * PI,
                    upper_angle: 0.25 * PI,
                    enable_motor: joint_index % 3 == 0,
                    max_motor_torque: 0.5,
                    enable_spring: joint_index % 4 == 0,
                    hertz: 2.0,
                    damping_ratio: 0.3,
                    ..RevoluteJointDef::default()
                };
                h.create_revolute_joint(a, b, &def)?;
                joint_index += 1;
            }
            prev = Some(b);
        }
    }
    Ok(h)
}

/// The Strict state hash of [`falling_hinges`] after 600 steps.
const FALLING_HINGES_600: u64 = 0x6d8d_1b88_43e4_3a77;

#[test]
fn falling_hinges_strict_golden_and_fast_matches_every_step() -> R {
    let mut strict = falling_hinges(Mode::Strict)?;
    let mut fast = falling_hinges(Mode::Fast)?;
    let mut again = falling_hinges(Mode::Strict)?;
    for step in 0..600 {
        strict.step(DT, MATH);
        fast.step(DT, MATH);
        again.step(DT, MATH);
        let s = strict.state_hash();
        assert_eq!(s, fast.state_hash(), "Fast differs from Strict at step {step}");
        assert_eq!(s, again.state_hash(), "two Strict runs differ at step {step}");
    }
    let hash = strict.state_hash();
    println!("falling hinges: 600-step Strict hash {hash:#018x}");
    assert_eq!(hash, FALLING_HINGES_600, "golden moved: {hash:#018x}");
    Ok(())
}

/// Every joint kind with its motor, spring and limit on, for saved-state and golden coverage.
fn all_joints(mode: Mode) -> Result<JointHarness, JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, mode);
    let ground = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let mut bodies = Vec::new();
    for i in 0..8 {
        bodies.push(h.create_body(&HarnessBodyDef {
            angular_velocity: Vec3::new(0.3, 0.1 * i as f32, 0.5),
            ..small_box(Vec3::new(1.0 + i as f32, 0.0, 0.0))
        })?);
    }
    let link = |a: Vec3| base(a, Vec3::new(-0.5, 0.0, 0.0));
    let threshold = JointDef {
        force_threshold: 8.0,
        torque_threshold: 2.0,
        ..link(Vec3::new(0.5, 0.0, 0.0))
    };
    h.create_revolute_joint(
        ground,
        bodies[0],
        &RevoluteJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            enable_spring: true,
            hertz: 3.0,
            enable_limit: true,
            lower_angle: -0.5,
            upper_angle: 0.5,
            enable_motor: true,
            max_motor_torque: 1.0,
            motor_speed: 0.5,
            ..RevoluteJointDef::default()
        },
    )?;
    h.create_spherical_joint(
        bodies[0],
        bodies[1],
        &SphericalJointDef {
            base: threshold,
            enable_spring: true,
            hertz: 2.0,
            enable_motor: true,
            max_motor_torque: 0.2,
            motor_velocity: Vec3::new(0.0, 1.0, 0.0),
            enable_cone_limit: true,
            cone_angle: 0.6,
            enable_twist_limit: true,
            lower_twist_angle: -0.4,
            upper_twist_angle: 0.4,
            ..SphericalJointDef::default()
        },
    )?;
    h.create_prismatic_joint(
        bodies[1],
        bodies[2],
        &PrismaticJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            enable_spring: true,
            hertz: 2.0,
            enable_limit: true,
            lower_translation: -0.2,
            upper_translation: 0.2,
            enable_motor: true,
            max_motor_force: 2.0,
            motor_speed: 0.3,
            ..PrismaticJointDef::default()
        },
    )?;
    h.create_weld_joint(
        bodies[2],
        bodies[3],
        &WeldJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            linear_hertz: 5.0,
            angular_hertz: 4.0,
            linear_damping_ratio: 0.5,
            angular_damping_ratio: 0.5,
        },
    )?;
    h.create_distance_joint(
        bodies[3],
        bodies[4],
        &DistanceJointDef {
            base: base(Vec3::ZERO, Vec3::ZERO),
            length: 1.0,
            enable_spring: true,
            hertz: 2.0,
            damping_ratio: 0.2,
            enable_limit: true,
            min_length: 0.8,
            max_length: 1.3,
            enable_motor: true,
            max_motor_force: 1.0,
            motor_speed: 0.1,
            ..DistanceJointDef::default()
        },
    )?;
    h.create_wheel_joint(
        bodies[4],
        bodies[5],
        &WheelJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            enable_suspension_limit: true,
            lower_suspension_limit: -0.1,
            upper_suspension_limit: 0.1,
            enable_spin_motor: true,
            max_spin_torque: 1.0,
            spin_speed: 4.0,
            enable_steering: true,
            max_steering_torque: 1.0,
            target_steering_angle: 0.2,
            enable_steering_limit: true,
            lower_steering_limit: -0.3,
            upper_steering_limit: 0.3,
            ..WheelJointDef::default()
        },
    )?;
    h.create_motor_joint(
        bodies[5],
        bodies[6],
        &MotorJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            linear_velocity: Vec3::new(0.0, 0.1, 0.0),
            max_velocity_force: 2.0,
            angular_velocity: Vec3::new(0.0, 0.0, 0.5),
            max_velocity_torque: 1.0,
            linear_hertz: 3.0,
            linear_damping_ratio: 0.7,
            max_spring_force: 50.0,
            angular_hertz: 3.0,
            angular_damping_ratio: 0.7,
            max_spring_torque: 20.0,
        },
    )?;
    h.create_filter_joint(bodies[6], bodies[7], &JointDef::default())?;
    let extra = h.create_revolute_joint(
        bodies[6],
        bodies[7],
        &RevoluteJointDef {
            base: link(Vec3::new(0.5, 0.0, 0.0)),
            ..RevoluteJointDef::default()
        },
    )?;
    let gone = h.create_revolute_joint(ground, bodies[7], &RevoluteJointDef::default())?;
    h.destroy_joint(gone)?;
    h.set_joint_enabled(extra, false)?;
    Ok(h)
}

fn save_restore_matches(mut h: JointHarness, before: usize, after: usize) -> R {
    run(&mut h, before);
    let bytes = to_bytes(&h).map_err(|_| JointError::InvalidDef)?;
    let mut back: JointHarness =
        from_bytes(&bytes, DetReadLimits::default()).map_err(|_| JointError::InvalidDef)?;
    assert_eq!(back.state_hash(), h.state_hash(), "restore changed the hash");
    for step in 0..after {
        h.step(DT, MATH);
        back.step(DT, MATH);
        assert_eq!(
            back.state_hash(),
            h.state_hash(),
            "restored run differs at step {step}"
        );
        assert_eq!(
            back.joint_events(),
            h.joint_events(),
            "restored events differ at step {step}"
        );
    }
    Ok(())
}

#[test]
fn falling_hinges_save_and_restore_mid_run() -> R {
    save_restore_matches(falling_hinges(Mode::Strict)?, 300, 300)
}

/// The Strict state hash of [`all_joints`] after 120 steps (covers every joint kind, including
/// spherical swing/twist and wheel steering `atan2` paths).
const ALL_JOINTS_120: u64 = 0x82f2_cf1f_002a_4b64;

#[test]
fn all_joints_strict_golden_and_fast_matches_every_step() -> R {
    let mut strict = all_joints(Mode::Strict)?;
    let mut fast = all_joints(Mode::Fast)?;
    let mut again = all_joints(Mode::Strict)?;
    for step in 0..120 {
        strict.step(DT, MATH);
        fast.step(DT, MATH);
        again.step(DT, MATH);
        let s = strict.state_hash();
        assert_eq!(s, fast.state_hash(), "Fast differs from Strict at step {step}");
        assert_eq!(s, again.state_hash(), "two Strict runs differ at step {step}");
    }
    let hash = strict.state_hash();
    println!("all joints: 120-step Strict hash {hash:#018x}");
    assert_eq!(hash, ALL_JOINTS_120, "golden moved: {hash:#018x}");
    Ok(())
}

#[test]
fn every_joint_kind_saves_and_restores() -> R {
    let h = all_joints(Mode::Strict)?;
    save_restore_matches(h, 90, 120)
}

#[test]
fn saved_state_changes_with_joint_settings() -> R {
    let mut h = all_joints(Mode::Strict)?;
    run(&mut h, 20);
    let base_hash = h.state_hash();
    let mut changed = h.clone();
    changed.set_joint_enabled(JointId(0), false)?;
    assert_ne!(changed.state_hash(), base_hash, "the enabled flag is not hashed");
    let mut changed = h.clone();
    changed.joints.get_mut(JointId(1))?.force_threshold = 9.0;
    assert_ne!(
        changed.state_hash(),
        base_hash,
        "the force threshold is not hashed"
    );
    let mut changed = h.clone();
    if let JointKind::Revolute(j) = &mut changed.joints.get_mut(JointId(0))?.kind {
        j.motor_speed = 0.6;
    }
    assert_ne!(changed.state_hash(), base_hash, "the motor target is not hashed");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// A revolute joint between a kinematic driver and a dynamic body

/// A kinematic body turning about Y drives a dynamic box through a revolute joint. Returns the world
/// after `steps` Strict steps and the joint.
fn kinematic_revolute_world(
    steps: usize,
) -> Result<(crate::World, crate::BodyId, crate::BodyId, JointId), JointError> {
    use crate::{BodyDef, BodyType, Shape, ShapeDef, World, WorldDef};
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let shape = || ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1));
    let driver = world
        .create_body(&BodyDef::new(BodyType::Kinematic, Vec3::ZERO, shape()))
        .map_err(|_| JointError::InvalidBody)?;
    let arm = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(1.0, 0.0, 0.0),
            shape(),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let mut def = RevoluteJointDef::default();
    def.base.local_frame_a = Transform::new(Vec3::new(1.0, 0.0, 0.0), Quaternion::IDENTITY);
    let joint = world.create_revolute_joint(driver, arm, &def)?;
    world.set_angular_velocity(driver, Vec3::new(0.0, 1.5, 0.0));
    for _ in 0..steps {
        world.step(DT);
    }
    Ok((world, driver, arm, joint))
}

#[test]
fn kinematic_revolute_joint_colors_only_the_dynamic_body_and_repeats_in_strict() -> R {
    let (world, driver, arm, joint) = kinematic_revolute_world(0)?;
    let color = world.joints.joints[joint.0 as usize]
        .as_ref()
        .ok_or(JointError::InvalidJoint)?
        .color;
    assert!(
        color >= 1 && (color as usize) < crate::constants::OVERFLOW_INDEX,
        "a kinematic-dynamic joint takes a dynamic-only color, got {color}"
    );
    for (k, c) in world.graph.colors.iter().enumerate() {
        assert!(
            !c.body_set.get(driver.raw()),
            "the kinematic body's bit is set in color {k}"
        );
    }
    assert!(
        world.graph.colors[color as usize].body_set.get(arm.raw()),
        "the dynamic body's bit is missing from the joint's color"
    );

    let (first, driver, _, _) = kinematic_revolute_world(120)?;
    let (second, _, _, _) = kinematic_revolute_world(120)?;
    assert_eq!(first.state_hash(), second.state_hash(), "two Strict runs differ");
    for (k, c) in first.graph.colors.iter().enumerate() {
        assert!(
            !c.body_set.get(driver.raw()),
            "the kinematic body's bit is set in color {k} after stepping"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Hanging-arm drive read-back (the facade drive scene, joints only)

fn rotation_angle(q: Quaternion) -> f32 {
    let (v, s) = if q.s < 0.0 {
        (q.v.scale(-1.0), -q.s)
    } else {
        (q.v, q.s)
    };
    2.0 * DetMath::atan2(MATH, v.length(), s)
}

/// The facade drive scene on the harness: a 4 kg box, COM 0.25 m along +X, ball joint at the
/// origin, three position motors at 400 N·m/rad and 40 N·m·s/rad. `recreate` destroys and
/// rebuilds the joint every step, which drops the warm start.
fn hanging_arm_drive(warm: bool, recreate: bool) -> Result<(f32, f32, f32, f32), JointError> {
    let gravity = Vec3::new(0.0, -9.81, 0.0);
    let mut h = JointHarness::new(gravity, 4, Mode::Strict);
    h.set_warm_starting(warm);
    let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::new(0.0, 5.0, 0.0)))?;
    let mut arm = HarnessBodyDef::solid_box(Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.25, 0.04, 0.04), 4.0);
    arm.local_center = Vec3::new(0.25, 0.0, 0.0);
    let body = h.create_body(&arm)?;
    let spring = SpringSettings::stiffness_and_damping(400.0, 40.0);
    let motor = MotorSettings::with_limits(spring, 1000.0, 1000.0);
    let mut def = SixDofJointDef {
        base: JointDef {
            local_frame_a: frame(Vec3::ZERO),
            local_frame_b: frame(Vec3::ZERO),
            ..JointDef::default()
        },
        ..SixDofJointDef::default()
    };
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
    for axis in [
        SixDofAxis::RotationX,
        SixDofAxis::RotationY,
        SixDofAxis::RotationZ,
    ] {
        def.make_free_axis(axis);
        let i = axis.index();
        def.motor_settings[i] = motor;
        def.motor_state[i] = MotorState::Position;
    }
    // Body A is the arm and body B the anchor, matching the facade (rapier body1, body2).
    let mut joint = h.create_six_dof_joint(body, anchor, &def)?;
    for _ in 0..302 {
        if recreate {
            h.destroy_joint(joint)?;
            joint = h.create_six_dof_joint(body, anchor, &def)?;
        }
        h.step(DT, MATH);
    }
    let q = h.transform(body)?.q;
    let sag = rotation_angle(q);
    let torque = h.joint_motor_torque(joint, DT)?.length();
    let (_, reaction) = h.joint_reaction(joint, DT)?;
    let w = h.angular_velocity(body)?.length();
    Ok((sag, torque, reaction, w))
}

/// Prints the settled sag and motor torque of the hanging-arm drive. The facade test expects
/// torque within 25% of the 9.81 N·m load.
#[test]
fn hanging_arm_drive_readback() -> R {
    let load = 4.0 * 9.81 * 0.25;
    for (warm, recreate, label) in [
        (true, false, "warm"),
        (false, false, "cold"),
        (true, true, "rebuilt"),
    ] {
        let (sag, torque, reaction, w) = hanging_arm_drive(warm, recreate)?;
        println!(
            "{label}: sag {sag:.5} rad (load/kp {:.5}), torque {torque:.3} N m, reaction {reaction:.3}, |w| {w:.5}, load {load:.3}",
            load / 400.0
        );
    }
    let (sag, torque, _, _) = hanging_arm_drive(true, false)?;
    assert!(
        (torque - load).abs() < load * 0.25,
        "torque {torque} against load {load}; sag {sag}"
    );
    Ok(())
}

/// A limit rewrite that does not change [`MotorState`] leaves the warm-start impulse bit for bit.
/// Turning the motors off clears it.
#[test]
fn motor_limit_update_keeps_the_warm_start_impulse() -> R {
    let mut h = JointHarness::new(Vec3::new(0.0, -9.81, 0.0), 4, Mode::Strict);
    let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::new(0.0, 5.0, 0.0)))?;
    let mut arm = HarnessBodyDef::solid_box(Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.25, 0.04, 0.04), 4.0);
    arm.local_center = Vec3::new(0.25, 0.0, 0.0);
    let body = h.create_body(&arm)?;
    let spring = SpringSettings::stiffness_and_damping(400.0, 40.0);
    let motor = MotorSettings::with_limits(spring, 1000.0, 1000.0);
    let mut def = SixDofJointDef {
        base: JointDef {
            local_frame_a: frame(Vec3::ZERO),
            local_frame_b: frame(Vec3::ZERO),
            ..JointDef::default()
        },
        ..SixDofJointDef::default()
    };
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
    for axis in [
        SixDofAxis::RotationX,
        SixDofAxis::RotationY,
        SixDofAxis::RotationZ,
    ] {
        def.make_free_axis(axis);
        let i = axis.index();
        def.motor_settings[i] = motor;
        def.motor_state[i] = MotorState::Position;
    }
    let joint = h.create_six_dof_joint(body, anchor, &def)?;
    for _ in 0..4 {
        h.step(DT, MATH);
    }
    let before = h.joint_motor_torque(joint, DT)?;
    assert!(before.length() > 0.0, "the warm start is zero");
    let (mut settings, state, target_position, target_velocity, target_angular, target_orientation) = {
        let j = h.joints.get(joint)?;
        let JointKind::SixDof(six) = &j.kind else {
            return Err(JointError::InvalidJoint);
        };
        (
            six.motor_settings,
            six.motor_state,
            six.target_position,
            six.target_velocity,
            six.target_angular_velocity,
            six.target_orientation,
        )
    };
    for row in &mut settings {
        row.set_torque_limit(500.0);
    }
    {
        let j = h.joints.get_mut(joint)?;
        let JointKind::SixDof(six) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        six.update_motors(
            &settings,
            &state,
            target_position,
            target_velocity,
            target_angular,
            target_orientation,
        )?;
    }
    let after = h.joint_motor_torque(joint, DT)?;
    assert_eq!(before.x.to_bits(), after.x.to_bits());
    assert_eq!(before.y.to_bits(), after.y.to_bits());
    assert_eq!(before.z.to_bits(), after.z.to_bits());

    let mut off = state;
    for row in &mut off[3..] {
        *row = MotorState::Off;
    }
    {
        let j = h.joints.get_mut(joint)?;
        let JointKind::SixDof(six) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        six.update_motors(
            &settings,
            &off,
            target_position,
            target_velocity,
            target_angular,
            target_orientation,
        )?;
    }
    let cleared = h.joint_motor_torque(joint, DT)?;
    assert_eq!(cleared.x.to_bits(), 0.0f32.to_bits());
    assert_eq!(cleared.y.to_bits(), 0.0f32.to_bits());
    assert_eq!(cleared.z.to_bits(), 0.0f32.to_bits());
    Ok(())
}

/// `project_locked_anchors` closes a locked six-dof anchor and leaves a distance joint, a soft
/// translation lock, a static body and a sleeping body where they are. [`World::step`] is not called.
#[test]
fn locked_anchor_projection_closes_a_gap_and_leaves_a_distance_joint() -> R {
    use crate::island::FIRST_SLEEPING_SET;
    use crate::{BodyDef, BodyType, Shape, ShapeDef, World, WorldDef};

    let shape = || ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1));
    let world = || {
        World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        })
    };
    let spawn = |world: &mut World, kind: BodyType, x: f32| {
        world
            .create_body(&BodyDef::new(kind, Vec3::new(x, 0.0, 0.0), shape()))
            .map_err(|_| JointError::InvalidBody)
    };
    let locked = |def: &mut SixDofJointDef| {
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
    };

    let mut pair = world();
    let a = spawn(&mut pair, BodyType::Dynamic, 0.0)?;
    let b = spawn(&mut pair, BodyType::Dynamic, 0.06)?;
    let mut def = SixDofJointDef::default();
    locked(&mut def);
    pair.create_six_dof_joint(a, b, &def)?;
    pair.project_locked_anchors(8);
    let gap = (pair.position(b) - pair.position(a)).length();
    assert!(gap < 1.0e-4, "locked anchors stayed {gap} m apart");
    assert_eq!(pair.linear_velocity(a), Vec3::ZERO);
    assert_eq!(pair.linear_velocity(b), Vec3::ZERO);
    assert_eq!(pair.rotation(a), Quaternion::IDENTITY);

    let mut held = world();
    let stat = spawn(&mut held, BodyType::Static, 0.0)?;
    let moving = spawn(&mut held, BodyType::Dynamic, 0.06)?;
    held.create_six_dof_joint(stat, moving, &def)?;
    held.project_locked_anchors(4);
    assert_eq!(held.position(stat).x.to_bits(), 0.0f32.to_bits());
    assert!(
        held.position(moving).x.abs() < 1.0e-4,
        "the dynamic body did not take the gap"
    );

    let mut rope = world();
    let c = spawn(&mut rope, BodyType::Dynamic, 0.0)?;
    let d = spawn(&mut rope, BodyType::Dynamic, 0.06)?;
    let distance = DistanceJointDef {
        length: 0.06,
        min_length: 0.06,
        max_length: 0.06,
        ..DistanceJointDef::default()
    };
    rope.create_distance_joint(c, d, &distance)?;
    rope.project_locked_anchors(8);
    assert_eq!(rope.position(c).x.to_bits(), 0.0f32.to_bits());
    assert_eq!(rope.position(d).x.to_bits(), 0.06f32.to_bits());

    let mut soft = world();
    let e = spawn(&mut soft, BodyType::Dynamic, 0.0)?;
    let f = spawn(&mut soft, BodyType::Dynamic, 0.06)?;
    def.limits_spring_settings[0] = SpringSettings::stiffness_and_damping(400.0, 40.0);
    soft.create_six_dof_joint(e, f, &def)?;
    soft.project_locked_anchors(8);
    assert_eq!(soft.position(e).x.to_bits(), 0.0f32.to_bits());
    assert_eq!(soft.position(f).x.to_bits(), 0.06f32.to_bits());

    let mut asleep = world();
    let g = spawn(&mut asleep, BodyType::Dynamic, 0.0)?;
    let h = spawn(&mut asleep, BodyType::Dynamic, 0.06)?;
    let mut hard = SixDofJointDef::default();
    locked(&mut hard);
    asleep.create_six_dof_joint(g, h, &hard)?;
    asleep.bodies[h.index()].set_index = FIRST_SLEEPING_SET;
    asleep.project_locked_anchors(8);
    assert_eq!(
        asleep.position(h).x.to_bits(),
        0.06f32.to_bits(),
        "a sleeping body moved"
    );
    assert!(
        (asleep.position(g) - asleep.position(h)).length() < 1.0e-4,
        "the awake body did not take the whole gap"
    );
    Ok(())
}

/// `project_locked_anchors` drops the part of a locked-anchor correction that points into a
/// touching static floor, and still applies the part that points back out.
///
/// The lower box rests on the floor. The upper box is then placed below it so the locked
/// translation error pulls the lower box down by 0.2 m. Continuous collision is off, so a
/// slow shape is not swept and only the static-contact clamp can keep the resting box up.
#[test]
fn locked_anchor_projection_respects_static_floor_contact() -> R {
    use crate::{BodyDef, BodyType, Shape, ShapeDef, World, WorldDef};

    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: false,
        enable_continuous: false,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(10.0, 0.5, 10.0)),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let lower = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.1, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let upper = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.4, 0.0),
            ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1)),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    for _ in 0..90 {
        world.step(1.0 / 60.0);
    }
    let y_before = world.position(lower).y;
    assert!(
        (y_before - 0.1).abs() < 0.05,
        "lower box is not resting on the floor: {y_before}"
    );
    // Identity anchors: placing `upper` 0.4 m below `lower` requests a downward correction.
    world.set_transform(
        upper,
        Transform::new(Vec3::new(0.0, y_before - 0.4, 0.0), Quaternion::IDENTITY),
    );
    let sep_y = world.position(upper).y - world.position(lower).y;
    assert!(
        sep_y < -0.2,
        "setup must pull the resting body downward, sep_y={sep_y}"
    );
    let upper_before = world.position(upper).y;
    let mut def = SixDofJointDef::default();
    def.base.local_frame_a.p = Vec3::ZERO;
    def.base.local_frame_b.p = Vec3::ZERO;
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
    world.create_six_dof_joint(lower, upper, &def)?;
    world.project_locked_anchors(1);
    let y_after = world.position(lower).y;
    assert!(
        y_after >= y_before - 1.0e-5,
        "anchor projection pushed resting body into static floor: {y_before} -> {y_after}"
    );
    let upper_after = world.position(upper).y;
    assert!(
        upper_after > upper_before + 0.05,
        "outward correction was dropped: {upper_before} -> {upper_after}"
    );
    Ok(())
}

/// `project_rotation_limits` clamps a limited hinge and a locked swing, and leaves a free axis,
/// an in-range hinge, a distance joint and a sleeping body where they are. [`World::step`] is
/// not called. Velocities and the sweep start stay.
#[test]
fn rotation_limit_projection_clamps_a_limited_hinge_and_leaves_a_free_axis() -> R {
    use super::part::{swing_twist_x, twist_angle_x};
    use crate::island::FIRST_SLEEPING_SET;
    use crate::{BodyDef, BodyType, Shape, ShapeDef, World, WorldDef};

    let shape = || ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1));
    let world = || {
        World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        })
    };
    let spawn = |world: &mut World, kind: BodyType, at: Vec3| {
        world
            .create_body(&BodyDef::new(kind, at, shape()))
            .map_err(|_| JointError::InvalidBody)
    };
    let hinge = |def: &mut SixDofJointDef| {
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        def.make_fixed_axis(SixDofAxis::RotationY);
        def.make_fixed_axis(SixDofAxis::RotationZ);
        def.set_limited_axis(SixDofAxis::RotationX, -1.0, 1.0);
    };
    let twist_of = |parent: Quaternion, child: Quaternion| {
        let (_, twist) = swing_twist_x(parent.inv_mul(child));
        twist_angle_x(twist, MATH)
    };
    let anchor_gap = |world: &World, a: crate::BodyId, b: crate::BodyId| {
        let pa = world.position(a) + world.rotation(a).rotate(Vec3::new(0.0, -0.3, 0.0));
        let pb = world.position(b) + world.rotation(b).rotate(Vec3::new(0.0, 0.15, 0.0));
        (pa - pb).length()
    };
    // Pose `child` so its anchor stays on the parent's anchor while its rotation becomes `rot`.
    let pose_about_anchor = |world: &mut World, child: crate::BodyId, rot: Quaternion| {
        let anchor = Vec3::new(0.0, -0.3, 0.0);
        let local_b = Vec3::new(0.0, 0.15, 0.0);
        let p = anchor - rot.rotate(local_b);
        world.set_transform(child, Transform::new(p, rot));
    };

    let mut pair = world();
    let a = spawn(&mut pair, BodyType::Dynamic, Vec3::ZERO)?;
    let b = spawn(&mut pair, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    let mut def = SixDofJointDef {
        base: base(Vec3::new(0.0, -0.3, 0.0), Vec3::new(0.0, 0.15, 0.0)),
        ..SixDofJointDef::default()
    };
    hinge(&mut def);
    pair.create_six_dof_joint(a, b, &def)?;
    let over = Quaternion::from_axis_angle(Vec3::X, 1.2, MATH);
    pose_about_anchor(&mut pair, b, over);
    pair.bodies[b.index()].linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    pair.bodies[b.index()].angular_velocity = Vec3::new(0.0, 0.25, 0.0);
    let center0_b = pair.bodies[b.index()].center0;
    let rotation0_b = pair.bodies[b.index()].rotation0;
    pair.project_rotation_limits(4);
    let angle = twist_of(pair.rotation(a), pair.rotation(b));
    assert!(
        (angle - 1.0).abs() < 1.0e-4,
        "limited hinge stayed at {angle} rad"
    );
    assert!(
        anchor_gap(&pair, a, b) < 1.0e-4,
        "hinge anchors opened to {} m",
        anchor_gap(&pair, a, b)
    );
    assert_eq!(pair.linear_velocity(b), Vec3::new(1.5, 0.0, 0.0));
    assert_eq!(pair.angular_velocity(b), Vec3::new(0.0, 0.25, 0.0));
    assert_eq!(pair.bodies[b.index()].center0, center0_b);
    assert_eq!(pair.bodies[b.index()].rotation0, rotation0_b);

    let mut swing = world();
    let c = spawn(&mut swing, BodyType::Dynamic, Vec3::ZERO)?;
    let d = spawn(&mut swing, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    swing.create_six_dof_joint(c, d, &def)?;
    let swung = Quaternion::from_axis_angle(Vec3::Y, 0.25, MATH);
    pose_about_anchor(&mut swing, d, swung);
    swing.project_rotation_limits(4);
    let (q_swing, q_twist) = swing_twist_x(swing.rotation(c).inv_mul(swing.rotation(d)));
    assert!(
        q_swing.v.y.abs() < 1.0e-4 && q_swing.v.z.abs() < 1.0e-4,
        "locked swing stayed at {:?}",
        q_swing.v
    );
    assert!(
        twist_angle_x(q_twist, MATH).abs() < 1.0e-4,
        "twist moved while clamping swing"
    );
    assert!(anchor_gap(&swing, c, d) < 1.0e-4);

    let mut inside = world();
    let e = spawn(&mut inside, BodyType::Dynamic, Vec3::ZERO)?;
    let f = spawn(&mut inside, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    inside.create_six_dof_joint(e, f, &def)?;
    let legal = Quaternion::from_axis_angle(Vec3::X, 0.2, MATH);
    pose_about_anchor(&mut inside, f, legal);
    let before = inside.rotation(f);
    inside.project_rotation_limits(4);
    assert_eq!(inside.rotation(f).v.x.to_bits(), before.v.x.to_bits());
    assert_eq!(inside.rotation(f).v.y.to_bits(), before.v.y.to_bits());
    assert_eq!(inside.rotation(f).v.z.to_bits(), before.v.z.to_bits());
    assert_eq!(inside.rotation(f).s.to_bits(), before.s.to_bits());

    let mut free = world();
    let g = spawn(&mut free, BodyType::Dynamic, Vec3::ZERO)?;
    let h = spawn(&mut free, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    let open = SixDofJointDef {
        base: base(Vec3::new(0.0, -0.3, 0.0), Vec3::new(0.0, 0.15, 0.0)),
        ..SixDofJointDef::default()
    };
    free.create_six_dof_joint(g, h, &open)?;
    pose_about_anchor(&mut free, h, legal);
    let free_before = free.rotation(h);
    free.project_rotation_limits(4);
    assert_eq!(free.rotation(h).s.to_bits(), free_before.s.to_bits());
    assert_eq!(free.rotation(h).v.x.to_bits(), free_before.v.x.to_bits());

    let mut rope = world();
    let i = spawn(&mut rope, BodyType::Dynamic, Vec3::ZERO)?;
    let j = spawn(&mut rope, BodyType::Dynamic, Vec3::new(0.06, 0.0, 0.0))?;
    rope.create_distance_joint(
        i,
        j,
        &DistanceJointDef {
            length: 0.06,
            min_length: 0.06,
            max_length: 0.06,
            ..DistanceJointDef::default()
        },
    )?;
    rope.set_transform(j, Transform::new(Vec3::new(0.06, 0.0, 0.0), legal));
    let rope_rot = rope.rotation(j);
    rope.project_rotation_limits(4);
    assert_eq!(rope.rotation(j).s.to_bits(), rope_rot.s.to_bits());
    assert_eq!(rope.position(j).x.to_bits(), 0.06f32.to_bits());

    let mut held = world();
    let stat = spawn(&mut held, BodyType::Static, Vec3::ZERO)?;
    let moving = spawn(&mut held, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    held.create_six_dof_joint(stat, moving, &def)?;
    pose_about_anchor(&mut held, moving, over);
    held.project_rotation_limits(4);
    assert_eq!(held.rotation(stat).s.to_bits(), 1.0f32.to_bits());
    assert_eq!(held.rotation(stat).v.x.to_bits(), 0.0f32.to_bits());
    let held_angle = twist_of(held.rotation(stat), held.rotation(moving));
    assert!(
        (held_angle - 1.0).abs() < 1.0e-4,
        "static parent left the hinge at {held_angle} rad"
    );

    let mut asleep = world();
    let p = spawn(&mut asleep, BodyType::Dynamic, Vec3::ZERO)?;
    let q = spawn(&mut asleep, BodyType::Dynamic, Vec3::new(0.0, -0.45, 0.0))?;
    asleep.create_six_dof_joint(p, q, &def)?;
    pose_about_anchor(&mut asleep, q, over);
    let sleeper = asleep.rotation(q);
    asleep.bodies[q.index()].set_index = FIRST_SLEEPING_SET;
    asleep.project_rotation_limits(4);
    assert_eq!(asleep.rotation(q).s.to_bits(), sleeper.s.to_bits());
    assert_eq!(asleep.rotation(q).v.x.to_bits(), sleeper.v.x.to_bits());
    let awake_angle = twist_of(asleep.rotation(p), asleep.rotation(q));
    assert!(
        (awake_angle - 1.0).abs() < 1.0e-4,
        "the awake body did not take the angle, left {awake_angle} rad"
    );
    Ok(())
}

/// `project_locked_anchors_with_deadband` leaves separations inside the deadband bit-unchanged,
/// closes only the excess beyond the deadband (never snapping below it), guards non-finite
/// deadbands, and is bit-deterministic across repeated runs (ADR-15914).
#[test]
fn locked_anchor_projection_with_deadband_leaves_sag_and_closes_excess_only() -> R {
    use crate::{BodyDef, BodyType, Shape, ShapeDef, World, WorldDef};

    let make_pair = |gap: f32| -> Result<(World, crate::BodyId, crate::BodyId), JointError> {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            enable_continuous: false,
            ..WorldDef::default()
        });
        let shape = || ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1));
        let a = world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape()))
            .map_err(|_| JointError::InvalidBody)?;
        let b = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(gap, 0.0, 0.0),
                shape(),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let mut def = SixDofJointDef::default();
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        world.create_six_dof_joint(a, b, &def)?;
        Ok((world, a, b))
    };

    let deadband = 2.0e-3_f32;

    // 0.35 mm sag (inside 2 mm deadband): untouched bit-for-bit.
    let (mut sag, a, b) = make_pair(3.5e-4)?;
    let a0 = sag.position(a);
    let b0 = sag.position(b);
    sag.project_locked_anchors_with_deadband(8, deadband);
    assert_eq!(sag.position(a).x.to_bits(), a0.x.to_bits());
    assert_eq!(sag.position(b).x.to_bits(), b0.x.to_bits());

    // Exact 2 mm deadband boundary: untouched bit-for-bit.
    let (mut edge, a, b) = make_pair(deadband)?;
    let a0 = edge.position(a);
    let b0 = edge.position(b);
    edge.project_locked_anchors_with_deadband(8, deadband);
    assert_eq!(edge.position(a).x.to_bits(), a0.x.to_bits());
    assert_eq!(edge.position(b).x.to_bits(), b0.x.to_bits());

    // 60 mm impact separation: closes only the 58 mm excess, landing on the 2 mm deadband.
    let (mut wide1, a1, b1) = make_pair(0.06)?;
    wide1.project_locked_anchors_with_deadband(8, deadband);
    let remaining = (wide1.position(b1) - wide1.position(a1)).length();
    assert!(
        (remaining - deadband).abs() < 1.0e-5,
        "excess-only projection left {remaining} m instead of {deadband} m"
    );

    // Determinism: a second identical run matches bit-for-bit.
    let (mut wide2, a2, b2) = make_pair(0.06)?;
    wide2.project_locked_anchors_with_deadband(8, deadband);
    assert_eq!(wide1.position(a1).x.to_bits(), wide2.position(a2).x.to_bits());
    assert_eq!(wide1.position(b1).x.to_bits(), wide2.position(b2).x.to_bits());

    // Non-finite deadbands do nothing.
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (mut w, a, b) = make_pair(0.06)?;
        w.project_locked_anchors_with_deadband(4, bad);
        assert_eq!(w.position(a).x.to_bits(), 0.0f32.to_bits());
        assert_eq!(w.position(b).x.to_bits(), 0.06f32.to_bits());
    }

    // Zero or negative deadband closes the full gap.
    let (mut zero, a, b) = make_pair(0.06)?;
    zero.project_locked_anchors_with_deadband(4, 0.0);
    assert!(
        (zero.position(b) - zero.position(a)).length() < 1.0e-5,
        "zero deadband did not close full gap"
    );

    // Contact-scoped deadband closes a free joint (no sticking contacts) past the 2 mm band
    // down to the 0.1 mm full-closure contract, while leaving a sticking-contact endpoint inside
    // its 2 mm deadband untouched.
    let (mut free_pair, fa, fb) = make_pair(3.5e-4)?;
    free_pair.project_locked_anchors_with_contact_deadband(8, deadband);
    assert!(
        (free_pair.position(fb) - free_pair.position(fa)).length() < 1.0e-5,
        "contact-scoped deadband failed to close a free joint without sticking contacts"
    );
    Ok(())
}

/// Anchor projection clamps inward normal AND tangential deltas against sticking non-partner
/// Static, Kinematic, and Dynamic contacts, while still allowing pure outward separation
/// (ADR-15914).
#[test]
fn locked_anchor_projection_clamps_sticking_dynamic_and_kinematic_contacts() -> R {
    use crate::{BodyDef, BodyType, Material, Shape, ShapeDef, World, WorldDef};

    let solid = |hx: f32, hy: f32, hz: f32| ShapeDef {
        material: Material {
            friction: 0.6,
            restitution: 0.0,
            ..Material::default()
        },
        ..ShapeDef::new(Shape::cuboid(hx, hy, hz))
    };

    for support_kind in [BodyType::Static, BodyType::Kinematic, BodyType::Dynamic] {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            enable_continuous: false,
            ..WorldDef::default()
        });
        // Floor holds the dynamic support in place; static/kinematic supports float on their own.
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, -0.5, 0.0),
                solid(10.0, 0.5, 10.0),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let _support = world
            .create_body(&BodyDef::new(
                support_kind,
                Vec3::new(0.0, 0.2, 0.0),
                solid(1.0, 0.2, 1.0),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let resting = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.5, 0.0),
                solid(0.1, 0.1, 0.1),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let puller = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(5.0, 5.0, 0.0),
                solid(0.1, 0.1, 0.1),
            ))
            .map_err(|_| JointError::InvalidBody)?;

        for _ in 0..90 {
            world.step(1.0 / 60.0);
        }
        let pos_before = world.position(resting);
        assert!(
            (pos_before.y - 0.5).abs() < 0.05,
            "{support_kind:?}: resting body did not settle on support: {pos_before:?}"
        );

        // Diagonal inward + tangential pull (+0.3 X, -0.3 Y): sticking contact drops both components.
        world.set_transform(
            puller,
            Transform::new(pos_before + Vec3::new(0.3, -0.3, 0.0), Quaternion::IDENTITY),
        );
        let mut def = SixDofJointDef::default();
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        world.create_six_dof_joint(resting, puller, &def)?;
        world.project_locked_anchors(1);
        let pos_after = world.position(resting);
        assert!(
            (pos_after - pos_before).length() < 1.0e-6,
            "{support_kind:?}: sticking contact allowed projection drift: {pos_before:?} -> {pos_after:?}"
        );

        // Outward + tangential pull (+0.3 X, +0.3 Y): sticking contact allows pure outward normal
        // lift while still suppressing the tangential drag.
        world.set_transform(
            puller,
            Transform::new(pos_after + Vec3::new(0.3, 0.3, 0.0), Quaternion::IDENTITY),
        );
        world.project_locked_anchors(1);
        let pos_lifted = world.position(resting);
        assert!(
            pos_lifted.y > pos_after.y + 0.05,
            "{support_kind:?}: outward separation was blocked: {pos_after:?} -> {pos_lifted:?}"
        );
        assert!(
            (pos_lifted.x - pos_after.x).abs() < 1.0e-5,
            "{support_kind:?}: tangential drag leaked during outward pull: {pos_after:?} -> {pos_lifted:?}"
        );
    }

    // Rocking body on a sticking static floor (|omega_rel| > 0.5 rad/s): inward normal remains
    // clamped against the floor while tangential projection is released so a pivoting foot can
    // close its ankle laterally (ADR-15914).
    {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            enable_continuous: false,
            ..WorldDef::default()
        });
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, -0.5, 0.0),
                solid(10.0, 0.5, 10.0),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let rocking = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.1, 0.0),
                solid(0.1, 0.1, 0.1),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let puller = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(5.0, 5.0, 0.0),
                solid(0.1, 0.1, 0.1),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        for _ in 0..90 {
            world.step(1.0 / 60.0);
        }
        let pos_before = world.position(rocking);
        world.set_angular_velocity(rocking, Vec3::new(0.0, 0.0, 1.0));
        world.set_transform(
            puller,
            Transform::new(pos_before + Vec3::new(0.3, -0.3, 0.0), Quaternion::IDENTITY),
        );
        let mut def = SixDofJointDef::default();
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        world.create_six_dof_joint(rocking, puller, &def)?;
        world.project_locked_anchors(1);
        let pos_after = world.position(rocking);
        assert!(
            pos_after.y >= pos_before.y - 1.0e-5,
            "rocking body penetrated static floor: {pos_before:?} -> {pos_after:?}"
        );
        assert!(
            pos_after.x > pos_before.x + 0.05,
            "rocking body on static floor stayed tangentially frozen: {pos_before:?} -> {pos_after:?}"
        );
    }

    // Unobstructed sticking dynamic non-partner: gentle inward normal delta (<= 1 cm) drops with
    // zero dynamic recoil, while a violent inward normal delta (> 1 cm) engages combined-mass
    // recoil without penetration.
    {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            gravity: Vec3::ZERO,
            enable_sleep: false,
            enable_continuous: false,
            ..WorldDef::default()
        });
        let cube = solid(0.1, 0.1, 0.1);
        let anchor_body = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, -5.0, 0.0),
                cube.clone(),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let limb = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.4, 0.0, 0.0),
                cube.clone(),
            ))
            .map_err(|_| JointError::InvalidBody)?;
        let obstacle = world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.2, 0.0, 0.0), cube))
            .map_err(|_| JointError::InvalidBody)?;
        // Equal and opposite normal forces press the two unobstructed cubes together in zero
        // gravity, establishing a live sticking manifold (final-substep normal_impulse > 0, zero
        // tangential impulse) with no wall or floor behind `obstacle`.
        for _ in 0..10 {
            let obs_p = world.position(obstacle);
            let limb_p = world.position(limb);
            world.apply_force(obstacle, Vec3::new(10.0, 0.0, 0.0), obs_p, true);
            world.apply_force(limb, Vec3::new(-10.0, 0.0, 0.0), limb_p, true);
            world.step(1.0 / 60.0);
        }
        assert!(
            world.touching_pairs().iter().any(|p| {
                (p.body_a == limb && p.body_b == obstacle) || (p.body_a == obstacle && p.body_b == limb)
            }),
            "expected a touching sticking contact between limb and unobstructed dynamic obstacle"
        );
        let limb0 = world.position(limb);
        let obs0 = world.position(obstacle);
        // Outward 0.35 mm pull while sticking: contact-scoped 2 mm deadband leaves elastic sag
        // bit-unchanged even along the unclamped outward normal.
        let mut sag = SixDofJointDef::default();
        sag.base.local_frame_a.p = Vec3::new(limb0.x + 3.5e-4, limb0.y + 5.0, limb0.z);
        sag.make_fixed_axis(SixDofAxis::TranslationX);
        sag.make_fixed_axis(SixDofAxis::TranslationY);
        sag.make_fixed_axis(SixDofAxis::TranslationZ);
        let j_sag = world.create_six_dof_joint(anchor_body, limb, &sag)?;
        world.project_locked_anchors_with_contact_deadband(4, 2.0e-3);
        assert_eq!(
            world.position(limb).x.to_bits(),
            limb0.x.to_bits(),
            "contact-scoped deadband moved a sticking endpoint inside the 2 mm deadband"
        );
        world.destroy_joint(j_sag)?;

        // Gentle 6 mm inward pull (<= 1 cm threshold): dropped with zero recoil.
        let mut gentle = SixDofJointDef::default();
        gentle.base.local_frame_a.p = Vec3::new(limb0.x - 6.0e-3, limb0.y + 5.0, limb0.z);
        gentle.make_fixed_axis(SixDofAxis::TranslationX);
        gentle.make_fixed_axis(SixDofAxis::TranslationY);
        gentle.make_fixed_axis(SixDofAxis::TranslationZ);
        let j_gentle = world.create_six_dof_joint(anchor_body, limb, &gentle)?;
        world.project_locked_anchors_with_deadband(4, 0.0);
        assert!(
            (world.position(limb) - limb0).length() < 1.0e-6,
            "gentle sticking dynamic pull leaked motion: {limb0:?} -> {:?}",
            world.position(limb)
        );
        assert!(
            (world.position(obstacle) - obs0).length() < 1.0e-6,
            "gentle sticking dynamic pull recoiled obstacle: {obs0:?} -> {:?}",
            world.position(obstacle)
        );
        world.destroy_joint(j_gentle)?;

        // Violent 60 mm inward pull (> 1 cm threshold): combined-mass recoil engages without penetration.
        let dist0 = limb0.x - obs0.x;
        let mut violent = SixDofJointDef::default();
        violent.base.local_frame_a.p = Vec3::new(limb0.x - 0.06, limb0.y + 5.0, limb0.z);
        violent.make_fixed_axis(SixDofAxis::TranslationX);
        violent.make_fixed_axis(SixDofAxis::TranslationY);
        violent.make_fixed_axis(SixDofAxis::TranslationZ);
        world.create_six_dof_joint(anchor_body, limb, &violent)?;
        world.project_locked_anchors_with_deadband(4, 0.0);
        let limb1 = world.position(limb);
        let obs1 = world.position(obstacle);
        assert!(
            limb1.x < limb0.x - 0.02,
            "violent sticking dynamic pull failed to close: {limb0:?} -> {limb1:?}"
        );
        assert!(
            obs1.x < obs0.x - 0.02,
            "violent sticking dynamic pull did not recoil obstacle: {obs0:?} -> {obs1:?}"
        );
        assert!(
            (limb1.x - obs1.x) >= dist0 - 1.0e-5,
            "violent sticking dynamic pull penetrated obstacle: dist {dist0} -> {}",
            limb1.x - obs1.x
        );
    }
    Ok(())
}

/// When a touching contact is frictionless or actively sliding on the friction cone boundary,
/// anchor projection still clamps inward normal motion while preserving tangential motion; and
/// contacts with an enabled joint partner are skipped so a joint can close onto its partner
/// (ADR-15914).
#[test]
fn locked_anchor_projection_allows_tangential_slide_when_not_sticking_and_skips_partner() -> R {
    use crate::{BodyDef, BodyType, Material, Shape, ShapeDef, World, WorldDef};

    let make_floor_and_box =
        |friction: f32, vx: f32| -> Result<(World, crate::BodyId, crate::BodyId), JointError> {
            let mut world = World::new(WorldDef {
                mode: Mode::Strict,
                enable_sleep: false,
                enable_continuous: false,
                ..WorldDef::default()
            });
            let mat = Material {
                friction,
                restitution: 0.0,
                ..Material::default()
            };
            let floor_shape = ShapeDef {
                material: mat,
                ..ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0))
            };
            let box_shape = ShapeDef {
                material: mat,
                ..ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1))
            };
            world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::new(0.0, -0.5, 0.0),
                    floor_shape,
                ))
                .map_err(|_| JointError::InvalidBody)?;
            let mut slider_def = BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 0.1, 0.0), box_shape.clone());
            slider_def.linear_velocity = Vec3::new(vx, 0.0, 0.0);
            let slider = world
                .create_body(&slider_def)
                .map_err(|_| JointError::InvalidBody)?;
            let puller = world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(0.0, 5.0, 0.0),
                    box_shape,
                ))
                .map_err(|_| JointError::InvalidBody)?;
            for _ in 0..10 {
                world.step(1.0 / 60.0);
            }
            Ok((world, slider, puller))
        };

    // Case 1: frictionless resting box; Case 2: frictioned box actively sliding at 5 m/s.
    for (label, friction, vx) in [("frictionless", 0.0, 0.0), ("sliding", 0.5, 5.0)] {
        let (mut world, slider, puller) = make_floor_and_box(friction, vx)?;
        if vx > 0.0 {
            assert!(
                world.linear_velocity(slider).x > 1.0,
                "{label}: box stopped sliding before projection"
            );
        }
        let before = world.position(slider);
        world.set_transform(
            puller,
            Transform::new(before + Vec3::new(0.4, -0.4, 0.0), Quaternion::IDENTITY),
        );
        let mut def = SixDofJointDef::default();
        def.make_fixed_axis(SixDofAxis::TranslationX);
        def.make_fixed_axis(SixDofAxis::TranslationY);
        def.make_fixed_axis(SixDofAxis::TranslationZ);
        world.create_six_dof_joint(slider, puller, &def)?;
        world.project_locked_anchors(1);
        let after = world.position(slider);
        assert!(
            after.y >= before.y - 1.0e-5,
            "{label}: inward normal leaked into floor: {before:?} -> {after:?}"
        );
        assert!(
            after.x > before.x + 0.05,
            "{label}: tangential component was wrongly suppressed: {before:?} -> {after:?}"
        );
    }

    // Case 3: touching enabled joint partner (collide_connected = true) is skipped by the clamp.
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        enable_continuous: false,
        ..WorldDef::default()
    });
    let box_shape = ShapeDef {
        material: Material {
            friction: 0.6,
            ..Material::default()
        },
        ..ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1))
    };
    let a = world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, box_shape.clone()))
        .map_err(|_| JointError::InvalidBody)?;
    let b = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.19, 0.0),
            box_shape,
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let mut def = SixDofJointDef::default();
    def.base.collide_connected = true;
    def.make_fixed_axis(SixDofAxis::TranslationX);
    def.make_fixed_axis(SixDofAxis::TranslationY);
    def.make_fixed_axis(SixDofAxis::TranslationZ);
    world.create_six_dof_joint(a, b, &def)?;
    // Step once to generate the touching contact between the joint partners.
    world.step(1.0 / 60.0);
    assert!(
        world
            .touching_pairs()
            .iter()
            .any(|p| (p.body_a == a && p.body_b == b) || (p.body_a == b && p.body_b == a)),
        "expected a touching contact between the joint partners"
    );
    // Pull b back to a slight touching offset and verify projection still closes onto partner a.
    world.set_transform(
        b,
        Transform::new(Vec3::new(0.05, 0.19, 0.0), Quaternion::IDENTITY),
    );
    world.project_locked_anchors(4);
    let gap = (world.position(b) - world.position(a)).length();
    assert!(
        gap < 1.0e-4,
        "contact with enabled joint partner blocked anchor closure: gap = {gap}"
    );

    // Case 4: unobstructed awake dynamic non-partner recoils by its inverse-mass share so
    // the jointed body never penetrates it while still closing its anchor.
    let mut free_world = World::new(WorldDef {
        mode: Mode::Strict,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        enable_continuous: false,
        ..WorldDef::default()
    });
    let cube = ShapeDef::new(Shape::cuboid(0.1, 0.1, 0.1));
    let anchor_body = free_world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -5.0, 0.0),
            cube.clone(),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let limb = free_world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.4, 0.0, 0.0),
            cube.clone(),
        ))
        .map_err(|_| JointError::InvalidBody)?;
    let obstacle = free_world
        .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.205, 0.0, 0.0), cube))
        .map_err(|_| JointError::InvalidBody)?;
    // Step once before creating the joint so obstacle and limb establish a live touching contact.
    free_world.set_linear_velocity(obstacle, Vec3::new(1.0, 0.0, 0.0));
    free_world.step(1.0 / 60.0);
    assert!(
        free_world.touching_pairs().iter().any(|p| {
            (p.body_a == limb && p.body_b == obstacle) || (p.body_a == obstacle && p.body_b == limb)
        }),
        "expected a touching contact between limb and free dynamic obstacle"
    );
    let mut def4 = SixDofJointDef::default();
    def4.base.local_frame_a.p = Vec3::new(0.0, 5.0, 0.0);
    def4.make_fixed_axis(SixDofAxis::TranslationX);
    def4.make_fixed_axis(SixDofAxis::TranslationY);
    def4.make_fixed_axis(SixDofAxis::TranslationZ);
    free_world.create_six_dof_joint(anchor_body, limb, &def4)?;
    let limb_x0 = free_world.position(limb).x;
    let obs_x0 = free_world.position(obstacle).x;
    let dist_before = limb_x0 - obs_x0;
    free_world.project_locked_anchors_with_deadband(8, 2.0e-3);
    let limb_x1 = free_world.position(limb).x;
    let obs_x1 = free_world.position(obstacle).x;
    assert!(
        limb_x1 < limb_x0 - 0.1,
        "limb failed to close toward anchor with free dynamic obstacle: {limb_x0} -> {limb_x1}"
    );
    assert!(
        obs_x1 < obs_x0 - 0.1,
        "free dynamic obstacle did not recoil out of the way: {obs_x0} -> {obs_x1}"
    );
    assert!(
        (limb_x1 - obs_x1) >= dist_before - 1.0e-5,
        "projection penetrated the dynamic obstacle: dist {dist_before} -> {}",
        limb_x1 - obs_x1
    );
    Ok(())
}

#[test]
fn distance_joint_rejects_negative_spring_and_motor_params() {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h
        .create_body(&HarnessBodyDef::fixed(Vec3::ZERO))
        .expect("valid test input");
    let b = h
        .create_body(&HarnessBodyDef::solid_box(Vec3::X, Vec3::new(0.1, 0.1, 0.1), 1.0))
        .expect("valid test input");
    let bad_damp = DistanceJointDef {
        enable_spring: true,
        hertz: 1.0,
        damping_ratio: -0.5 * (1.0 / 240.0) * (2.0 * PI),
        ..DistanceJointDef::default()
    };
    assert_eq!(
        h.create_distance_joint(a, b, &bad_damp),
        Err(JointError::InvalidDef)
    );
    let bad_motor = DistanceJointDef {
        enable_spring: true,
        enable_motor: true,
        max_motor_force: -10.0,
        ..DistanceJointDef::default()
    };
    assert_eq!(
        h.create_distance_joint(a, b, &bad_motor),
        Err(JointError::InvalidDef)
    );
}

#[test]
fn harness_rejects_bad_mass_inertia_damping_and_nan_dt() {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let subnormal = HarnessBodyDef {
        mass: 1.0e-42_f32,
        ..HarnessBodyDef::default()
    };
    assert_eq!(h.create_body(&subnormal), Err(JointError::InvalidDef));
    let nan_inertia = HarnessBodyDef {
        inertia: Mat3::diagonal(f32::NAN, 1.0, 1.0),
        ..HarnessBodyDef::default()
    };
    assert_eq!(h.create_body(&nan_inertia), Err(JointError::InvalidDef));
    let b = h
        .create_body(&HarnessBodyDef::default())
        .expect("valid test input");
    h.step(f32::NAN, &PinnedLibm);
    assert!(h.transform(b).expect("valid test input").p.is_finite());
}

#[test]
fn spherical_twist_limit_at_180_deg_swing_stays_finite() {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h
        .create_body(&HarnessBodyDef::fixed(Vec3::ZERO))
        .expect("valid test input");
    let b = h
        .create_body(&HarnessBodyDef {
            rotation: Quaternion::new(Vec3::X, 0.0),
            ..HarnessBodyDef::default()
        })
        .expect("valid test input");
    let def = SphericalJointDef {
        enable_twist_limit: true,
        lower_twist_angle: -0.5,
        upper_twist_angle: 0.5,
        ..SphericalJointDef::default()
    };
    h.create_spherical_joint(a, b, &def).expect("valid test input");
    h.step(1.0 / 60.0, &PinnedLibm);
    assert!(h.angular_velocity(b).expect("valid test input").is_finite());
    assert!(h.transform(b).expect("valid test input").q.v.is_finite());
}

#[test]
fn wheel_steering_near_gimbal_lock_stays_finite() {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h
        .create_body(&HarnessBodyDef::fixed(Vec3::ZERO))
        .expect("valid test input");
    let b = h
        .create_body(&HarnessBodyDef::default())
        .expect("valid test input");
    let def = WheelJointDef {
        base: JointDef {
            local_frame_a: Transform::new(Vec3::ZERO, Quaternion::new(Vec3::new(0.5, -0.5, 0.5), 0.5)),
            local_frame_b: Transform::new(Vec3::ZERO, Quaternion::new(Vec3::new(1.0e-21, 0.0, 0.0), 1.0)),
            ..JointDef::default()
        },
        enable_steering: true,
        max_steering_torque: 10.0,
        ..WheelJointDef::default()
    };
    h.create_wheel_joint(a, b, &def).expect("valid test input");
    h.step(1.0 / 60.0, &PinnedLibm);
    assert!(h.angular_velocity(b).expect("valid test input").is_finite());
    assert!(h.transform(b).expect("valid test input").q.v.is_finite());
}

#[test]
fn wheel_joint_rejects_negative_params_and_inverted_steering_limits() {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h
        .create_body(&HarnessBodyDef::fixed(Vec3::ZERO))
        .expect("valid test input");
    let b = h
        .create_body(&HarnessBodyDef::default())
        .expect("valid test input");
    let bad_damp = WheelJointDef {
        suspension_damping_ratio: -0.5 * (1.0 / 240.0) * (2.0 * PI),
        ..WheelJointDef::default()
    };
    assert_eq!(h.create_wheel_joint(a, b, &bad_damp), Err(JointError::InvalidDef));
    let bad_spin = WheelJointDef {
        enable_spin_motor: true,
        max_spin_torque: -10.0,
        ..WheelJointDef::default()
    };
    assert_eq!(h.create_wheel_joint(a, b, &bad_spin), Err(JointError::InvalidDef));
    let bad_steer = WheelJointDef {
        enable_steering: true,
        enable_steering_limit: true,
        lower_steering_limit: 0.5,
        upper_steering_limit: -0.5,
        ..WheelJointDef::default()
    };
    assert_eq!(
        h.create_wheel_joint(a, b, &bad_steer),
        Err(JointError::InvalidDef)
    );
}
