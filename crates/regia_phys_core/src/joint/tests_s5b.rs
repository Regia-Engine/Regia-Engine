// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests and 600-step Strict golden for the S5b Jolt-derived Soft Step joints
//! (`Cone`, `SwingTwist`, `SixDof`, `MotorSettings`, `SpringSettings`, and `joint::part`).

use super::part::{Ellipse, swing_twist_x};
use super::*;
use crate::constants::PI;
use crate::det_math::{DetMath, Mode, PinnedLibm};
use crate::float::{det_clamp, det_max};
use crate::linalg::{Quaternion, Transform, Vec2, Vec3, sqrt};
use crate::state::{DetReadLimits, from_bytes, to_bytes};

type R = Result<(), JointError>;

const DT: f32 = 1.0 / 60.0;
const GRAVITY: Vec3 = Vec3::new(0.0, -10.0, 0.0);
const MATH: &PinnedLibm = &PinnedLibm;
const DEG: f32 = PI / 180.0;

fn frame(p: Vec3) -> Transform {
    Transform::new(p, Quaternion::IDENTITY)
}

fn base(a: Vec3, b: Vec3) -> JointDef {
    JointDef {
        local_frame_a: frame(a),
        local_frame_b: frame(b),
        ..JointDef::default()
    }
}

fn small_box(p: Vec3) -> HarnessBodyDef {
    HarnessBodyDef::solid_box(p, Vec3::new(0.1, 0.1, 0.1), 1.0)
}

fn step_n(h: &mut JointHarness, steps: usize) {
    for _ in 0..steps {
        h.step(DT, MATH);
    }
}

/// Angular excess (radians) of `q_swing` outside an elliptical cone with half-angles
/// `(plane_y_half, normal_z_half)`. Zero when inside or on the ellipse.
fn elliptical_cone_excess(q_swing: Quaternion, plane_y_half: f32, normal_z_half: f32) -> f32 {
    let q = if q_swing.s < 0.0 {
        super::negate_quat(q_swing)
    } else {
        q_swing
    };
    let ea = DetMath::sin(MATH, 0.5 * plane_y_half);
    let eb = DetMath::sin(MATH, 0.5 * normal_z_half);
    let ellipse = Ellipse::new(ea, eb);
    let pt = Vec2::new(q.v.y, q.v.z);
    if ellipse.is_inside(pt) {
        return 0.0;
    }
    let closest = ellipse.closest_point(pt);
    let cw = sqrt(det_max(0.0, 1.0 - closest.x * closest.x - closest.y * closest.y));
    let q_clamped = Quaternion::new(Vec3::new(0.0, closest.x, closest.y), cw);
    let current_x = q.rotate(Vec3::X);
    let desired_x = q_clamped.rotate(Vec3::X);
    let cross = desired_x.cross(current_x);
    DetMath::atan2(MATH, cross.length(), desired_x.dot(current_x))
}

/// Analytic closed-form damped harmonic oscillator `x(t)` with `x(0) = x0`, `v(0) = 0`,
/// natural frequency `hz` (Hz), and damping ratio `zeta`.
fn analytic_damped_spring(x0: f32, hz: f32, zeta: f32, t: f32) -> f32 {
    let omega = 2.0 * PI * hz;
    if (zeta - 1.0).abs() < 1.0e-5 {
        x0 * (1.0 + omega * t) * DetMath::exp(MATH, -omega * t)
    } else if zeta < 1.0 {
        let s = sqrt(1.0 - zeta * zeta);
        let wd = omega * s;
        let (sin_t, cos_t) = DetMath::sin_cos(MATH, wd * t);
        x0 * DetMath::exp(MATH, -zeta * omega * t) * (cos_t + (zeta / s) * sin_t)
    } else {
        let gamma = omega * sqrt(zeta * zeta - 1.0);
        let r1 = -zeta * omega + gamma;
        let r2 = -zeta * omega - gamma;
        x0 * (r1 * DetMath::exp(MATH, r2 * t) - r2 * DetMath::exp(MATH, r1 * t)) / (r1 - r2)
    }
}

// ---------------------------------------------------------------------------------------------
// Unit tests for constraint-part math (spring mapping, swing-twist, ellipse)

#[test]
fn spring_settings_mapping_matches_exact_stiffness_damping() {
    let m_eff = 2.5f32;
    let hz = 3.0f32;
    let zeta = 0.7f32;
    let h = DT / 4.0;
    let omega = 2.0 * PI * hz;
    let k = m_eff * omega * omega;
    let c = 2.0 * m_eff * zeta * omega;

    let s_freq = SpringSettings::frequency_and_damping(hz, zeta);
    let s_stiff = SpringSettings::stiffness_and_damping(k, c);
    let s_norm = SpringSettings::mass_normalized(omega * omega, 2.0 * zeta * omega);

    let (hz_s, z_s) = s_stiff.to_hertz_damping(m_eff).expect("positive stiffness");
    let (hz_n, z_n) = s_norm.to_hertz_damping(m_eff).expect("positive stiffness");
    assert!((hz_s - hz).abs() < 1.0e-5, "{hz_s} vs {hz}");
    assert!((z_s - zeta).abs() < 1.0e-5, "{z_s} vs {zeta}");
    assert!((hz_n - hz).abs() < 1.0e-5, "{hz_n} vs {hz}");
    assert!((z_n - zeta).abs() < 1.0e-5, "{z_n} vs {zeta}");

    let soft_f = s_freq.to_softness(m_eff, h);
    let soft_s = s_stiff.to_softness(m_eff, h);
    let soft_n = s_norm.to_softness(m_eff, h);
    assert!((soft_f.bias_rate - soft_s.bias_rate).abs() < 1.0e-4);
    assert!((soft_f.mass_scale - soft_s.mass_scale).abs() < 1.0e-6);
    assert!((soft_f.impulse_scale - soft_s.impulse_scale).abs() < 1.0e-6);
    assert!((soft_f.bias_rate - soft_n.bias_rate).abs() < 1.0e-4);

    // Pure damper (k = 0, c > 0) gives zero bias_rate and exact implicit viscous damping.
    let damper = SpringSettings::stiffness_and_damping(0.0, 4.0);
    let soft_d = damper.to_softness(m_eff, h);
    let expected_a2 = h * 4.0 / m_eff;
    assert_eq!(soft_d.bias_rate, 0.0);
    assert!((soft_d.mass_scale - expected_a2 / (1.0 + expected_a2)).abs() < 1.0e-6);
    assert!((soft_d.impulse_scale - 1.0 / (1.0 + expected_a2)).abs() < 1.0e-6);
}

#[test]
fn swing_twist_decomposition_round_trips_and_separates_axes() {
    let axes = [
        (0.0, 0.0, 0.0),
        (0.7, 0.3, -0.4),
        (-1.2, 0.9, 0.5),
        (2.8, -0.6, 1.1),
        (0.0, PI, 0.0),
        (0.0, 0.0, PI),
    ];
    for (ax, ay, az) in axes {
        let q = part::euler_xyz_to_quat(Vec3::new(ax, ay, az), MATH);
        let (swing, twist) = swing_twist_x(q);
        assert!(swing.v.x.abs() < 1.0e-6, "swing x nonzero: {swing:?}");
        assert!(
            twist.v.y.abs() < 1.0e-6 && twist.v.z.abs() < 1.0e-6,
            "twist yz nonzero: {twist:?}"
        );
        let recomposed = swing.mul_quat(twist);
        let dot = super::dot_quat(q, recomposed).abs();
        assert!(
            (1.0 - dot) < 1.0e-5,
            "recomposed mismatch for ({ax},{ay},{az}): dot={dot}"
        );
    }
}

#[test]
fn ellipse_closest_point_lies_on_boundary_and_is_normal() {
    let e = Ellipse::new(0.6, 0.25);
    for (px, py) in [(0.9, 0.0), (0.0, 0.7), (0.8, 0.6), (-0.7, 0.5), (0.3, -0.8)] {
        let p = Vec2::new(px, py);
        assert!(!e.is_inside(p));
        let c = e.closest_point(p);
        let on_curve = (c.x / e.a) * (c.x / e.a) + (c.y / e.b) * (c.y / e.b);
        assert!((on_curve - 1.0).abs() < 1.0e-4, "not on ellipse: {on_curve}");
        // Displacement (p - c) must be parallel to outward normal (c.x/a^2, c.y/b^2).
        let dx = p.x - c.x;
        let dy = p.y - c.y;
        let nx = c.x / (e.a * e.a);
        let ny = c.y / (e.b * e.b);
        let cross = (dx * ny - dy * nx).abs();
        assert!(cross < 1.0e-4, "normal residual {cross} at ({px}, {py})");
    }
}

// ---------------------------------------------------------------------------------------------
// Acceptance 1: SwingTwist under 50 m/s hit (elliptical cone + twist + pyramid) & ConeJoint

#[derive(Default)]
struct SwingTwistHitMetrics {
    peak_swing_deg: f32,
    late_swing_deg: f32,
    peak_twist_deg: f32,
    late_twist_deg: f32,
    peak_gap_m: f32,
    late_gap_m: f32,
}

// The compliant reference response includes finite impact excess. ADR-14375 records the
// profile coefficients and separate rounding budgets for swing and twist; ADR-14732 re-measured the
// peaks after the world inverse inertia moved to Box3D's `(R * I) * R^T` association order.
const IMPACT_SWING_ROUNDING_RAD: f32 = 128.0 * f32::EPSILON;
const IMPACT_TWIST_ROUNDING_RAD: f32 = 32.0 * f32::EPSILON;
const DEFAULT_IMPACT_PEAKS_DEG: [(f32, f32); 3] =
    [(0.586_268, 0.000_085), (2.025_436, 0.049_659), (0.980_931, 0.0)];
const HEAVY_IMPACT_PEAKS_DEG: [(f32, f32); 3] =
    [(0.586_370, 0.000_007), (1.047_178, 0.0), (0.959_279, 0.249_247)];

fn hit_peaks_match_reference(m: &SwingTwistHitMetrics, reference: (f32, f32)) -> bool {
    (m.peak_swing_deg - reference.0).abs() * DEG <= IMPACT_SWING_ROUNDING_RAD
        && (m.peak_twist_deg - reference.1).abs() * DEG <= IMPACT_TWIST_ROUNDING_RAD
}

#[test]
fn ff_impact_peak_oracle_includes_transients_and_compliance() {
    let settled = SwingTwistHitMetrics::default();
    assert!(hit_peaks_match_reference(&settled, (0.0, 0.0)));
    let swing_hit = SwingTwistHitMetrics {
        peak_swing_deg: 20.0,
        ..SwingTwistHitMetrics::default()
    };
    assert!(!hit_peaks_match_reference(&swing_hit, (0.0, 0.0)));
    let twist_hit = SwingTwistHitMetrics {
        peak_twist_deg: 0.25,
        ..SwingTwistHitMetrics::default()
    };
    assert!(!hit_peaks_match_reference(&twist_hit, (0.0, 0.0)));
    // Missing early samples or an extra hard projection must not erase a compliant transient.
    assert!(!hit_peaks_match_reference(&settled, (0.5, 0.0)));
    assert!(!hit_peaks_match_reference(&settled, (0.0, 0.25)));
}

/// Run a hanging 1 m rod attached by an elliptical-cone `SwingTwist` joint (local X pointing
/// straight down along world -Y, local Y along world +X, local Z along world +Z) hit at 50 m/s
/// along `hit_vel` plus spin `hit_twist_w` about the rod axis, measuring swing excess outside the
/// ellipse, twist excess, and anchor separation.
fn swing_twist_hit_case(
    profile: JointProfile,
    plane_half: f32,
    normal_half: f32,
    twist_range: (f32, f32),
    hit_vel: Vec3,
    hit_twist_w: f32,
    max_friction_torque: f32,
) -> Result<SwingTwistHitMetrics, JointError> {
    let mut h = JointHarness::new(GRAVITY, profile.substeps, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    // 1 m rod hanging straight down along -Y, center of mass at y = -0.5.
    let b = h.create_body(&HarnessBodyDef::solid_box(
        Vec3::new(0.0, -0.5, 0.0),
        Vec3::new(0.05, 0.5, 0.05),
        1.0,
    ))?;
    // Local frame with X = (0, -1, 0) (down), Y = (1, 0, 0) (normal), Z = (0, 0, 1) (plane).
    let fa = SwingTwistJointDef::frame_from_axes(Vec3::ZERO, Vec3::new(0.0, -1.0, 0.0), Vec3::Z)
        .expect("orthonormal frame");
    let fb =
        SwingTwistJointDef::frame_from_axes(Vec3::new(0.0, 0.5, 0.0), Vec3::new(0.0, -1.0, 0.0), Vec3::Z)
            .expect("orthonormal frame");
    let def = SwingTwistJointDef {
        base: profile.apply_to(JointDef {
            local_frame_a: fa,
            local_frame_b: fb,
            ..JointDef::default()
        }),
        swing_type: SwingType::Cone,
        normal_half_cone_angle: normal_half,
        plane_half_cone_angle: plane_half,
        twist_min_angle: twist_range.0,
        twist_max_angle: twist_range.1,
        max_friction_torque,
        ..SwingTwistJointDef::default()
    };
    let j = h.create_swing_twist_joint(a, b, &def)?;
    step_n(&mut h, 30);

    // Deliver the 50 m/s hit + twist impulse about the rod axis (-Y).
    h.set_linear_velocity(b, hit_vel)?;
    h.set_angular_velocity(b, Vec3::new(0.0, -hit_twist_w, 0.0))?;

    let mut m = SwingTwistHitMetrics {
        peak_swing_deg: 0.0,
        late_swing_deg: 0.0,
        peak_twist_deg: 0.0,
        late_twist_deg: 0.0,
        peak_gap_m: 0.0,
        late_gap_m: 0.0,
    };
    let mut observations = 0;
    for step in 0..240 {
        h.step_observed(DT, MATH, |joints, states| {
            let rel = ff_substep_relative(joints.get(j).expect("live joint"), states);
            let (swing, twist_q) = swing_twist_x(rel);
            let twist = part::twist_angle_x(twist_q, MATH);
            m.peak_swing_deg = det_max(
                m.peak_swing_deg,
                elliptical_cone_excess(swing, plane_half, normal_half) / DEG,
            );
            m.peak_twist_deg = det_max(
                m.peak_twist_deg,
                det_max(det_max(twist - twist_range.1, twist_range.0 - twist), 0.0) / DEG,
            );
            observations += 1;
        });
        let (q_swing, _, twist) = h.joint_swing_twist_x(j, MATH)?;
        let swing_deg = elliptical_cone_excess(q_swing, plane_half, normal_half) / DEG;
        let twist_deg = det_max(det_max(twist - twist_range.1, twist_range.0 - twist), 0.0) / DEG;
        let gap_m = h.joint_separation(j)?.length();
        m.peak_swing_deg = det_max(m.peak_swing_deg, swing_deg);
        m.peak_twist_deg = det_max(m.peak_twist_deg, twist_deg);
        m.peak_gap_m = det_max(m.peak_gap_m, gap_m);
        if step >= 15 {
            m.late_swing_deg = det_max(m.late_swing_deg, swing_deg);
            m.late_twist_deg = det_max(m.late_twist_deg, twist_deg);
            m.late_gap_m = det_max(m.late_gap_m, gap_m);
        }
    }
    assert_eq!(observations, 240 * profile.substeps);
    Ok(m)
}

#[test]
fn acceptance_1_swing_twist_50ms_hit_elliptical_and_twist() -> R {
    // Elliptical cone: 40 deg plane half-angle (swinging in Z), 20 deg normal half-angle
    // (swinging in X), asymmetric twist [-25 deg, +35 deg].
    let plane_half = 40.0 * DEG;
    let normal_half = 20.0 * DEG;
    let twist_range = (-25.0 * DEG, 35.0 * DEG);

    let cases = [
        (
            "normal-axis hit (X, 20 deg, frictionless)",
            Vec3::new(50.0, 0.0, 0.0),
            40.0,
            0.0,
        ),
        (
            "plane-axis hit (Z, 40 deg, frictionless)",
            Vec3::new(0.0, 0.0, 50.0),
            -40.0,
            0.0,
        ),
        (
            "diagonal hit (XZ ellipse, frictionless)",
            Vec3::new(50.0 * 0.6, 0.0, 50.0 * 0.8),
            35.0,
            0.0,
        ),
    ];

    for (case_index, (label, hit_vel, hit_w, friction)) in cases.into_iter().enumerate() {
        let def_m = swing_twist_hit_case(
            JointProfile::DEFAULT,
            plane_half,
            normal_half,
            twist_range,
            hit_vel,
            hit_w,
            friction,
        )?;
        let heavy_m = swing_twist_hit_case(
            JointProfile::JOINT_HEAVY,
            plane_half,
            normal_half,
            twist_range,
            hit_vel,
            hit_w,
            friction,
        )?;
        println!(
            "SwingTwist 50 m/s {label} | DEFAULT (4/60): peak swing={:.6} deg twist={:.6} deg gap={:.4} m; late swing={:.3} deg twist={:.3} deg gap={:.4} m",
            def_m.peak_swing_deg,
            def_m.peak_twist_deg,
            def_m.peak_gap_m,
            def_m.late_swing_deg,
            def_m.late_twist_deg,
            def_m.late_gap_m,
        );
        println!(
            "SwingTwist 50 m/s {label} | JOINT_HEAVY (6/90): peak swing={:.6} deg twist={:.6} deg gap={:.4} m; late swing={:.3} deg twist={:.3} deg gap={:.4} m",
            heavy_m.peak_swing_deg,
            heavy_m.peak_twist_deg,
            heavy_m.peak_gap_m,
            heavy_m.late_swing_deg,
            heavy_m.late_twist_deg,
            heavy_m.late_gap_m,
        );
        assert!(
            hit_peaks_match_reference(&def_m, DEFAULT_IMPACT_PEAKS_DEG[case_index]),
            "{label} DEFAULT peak swing {} / twist {} degrees differs from the compliant reference",
            def_m.peak_swing_deg,
            def_m.peak_twist_deg
        );
        assert!(
            hit_peaks_match_reference(&heavy_m, HEAVY_IMPACT_PEAKS_DEG[case_index]),
            "{label} JOINT_HEAVY peak swing {} / twist {} degrees differs from the compliant reference",
            heavy_m.peak_swing_deg,
            heavy_m.peak_twist_deg
        );
        assert!(
            heavy_m.late_swing_deg <= 1.0,
            "{label} JOINT_HEAVY late swing {} degrees",
            heavy_m.late_swing_deg
        );
        assert!(
            heavy_m.late_twist_deg <= 1.0,
            "{label} JOINT_HEAVY late twist {} degrees",
            heavy_m.late_twist_deg
        );
        assert!(
            heavy_m.late_gap_m < 0.01,
            "{label} JOINT_HEAVY late gap {:.4} m >= 0.01 m",
            heavy_m.late_gap_m
        );
        // DEFAULT regression bounds (generous, verified against measured values).
        assert!(
            def_m.late_swing_deg <= 2.5,
            "{label} DEFAULT late swing {:.3} deg",
            def_m.late_swing_deg
        );
        assert!(
            def_m.late_twist_deg <= 2.5,
            "{label} DEFAULT late twist {:.3} deg",
            def_m.late_twist_deg
        );
    }

    // Verify elliptical axes independently: 45 deg in plane (about Y) and 15 deg in normal (about Z).
    let drive_to_stop = |vel: Vec3| -> Result<(f32, f32, f32), JointError> {
        let mut h = JointHarness::new(Vec3::ZERO, 6, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&small_box(Vec3::ZERO))?;
        let def = SwingTwistJointDef {
            base: JointProfile::JOINT_HEAVY.apply_to(JointDef::default()),
            swing_type: SwingType::Cone,
            plane_half_cone_angle: 45.0 * DEG,
            normal_half_cone_angle: 15.0 * DEG,
            twist_min_angle: -10.0 * DEG,
            twist_max_angle: 10.0 * DEG,
            swing_motor_state: MotorState::Velocity,
            swing_motor_settings: MotorSettings::with_limits(SpringSettings::default(), 0.0, 20.0),
            target_angular_velocity: vel,
            ..SwingTwistJointDef::default()
        };
        let j = h.create_swing_twist_joint(a, b, &def)?;
        step_n(&mut h, 120);
        let (qs, _, _) = h.joint_swing_twist_x(j, MATH)?;
        let ay = 2.0 * DetMath::atan2(MATH, qs.v.y.abs(), qs.s) / DEG;
        let az = 2.0 * DetMath::atan2(MATH, qs.v.z.abs(), qs.s) / DEG;
        let exc = elliptical_cone_excess(qs, 45.0 * DEG, 15.0 * DEG) / DEG;
        Ok((ay, az, exc))
    };

    let (ang_y, _, exc_y) = drive_to_stop(Vec3::new(0.0, 4.0, 0.0))?;
    let (_, ang_z, exc_z) = drive_to_stop(Vec3::new(0.0, 0.0, 4.0))?;
    println!(
        "elliptical cone distinct axes: plane={ang_y:.2} deg (45, excess={exc_y:.3}), normal={ang_z:.2} deg (15, excess={exc_z:.3})"
    );
    assert!(
        ang_y > 43.5 && ang_y < 46.0 && exc_y <= 1.0,
        "elliptical plane axis expected ~45 deg, got {ang_y:.2} deg (excess {exc_y:.3})"
    );
    assert!(
        ang_z > 13.5 && ang_z < 16.0 && exc_z <= 1.0,
        "elliptical normal axis expected ~15 deg, got {ang_z:.2} deg (excess {exc_z:.3})"
    );
    Ok(())
}

#[test]
fn swing_twist_pyramid_and_cone_joint_limits_hold() -> R {
    // 1. Pyramid swing limits: asymmetric Y in [-15, 35] deg, Z in [-25, 10] deg.
    let mut h = JointHarness::new(Vec3::ZERO, 6, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::ZERO))?;
    let def = SwingTwistJointDef {
        base: JointProfile::JOINT_HEAVY.apply_to(JointDef::default()),
        swing_type: SwingType::Pyramid,
        plane_half_cone_angle: 35.0 * DEG,
        normal_half_cone_angle: 20.0 * DEG,
        twist_min_angle: -15.0 * DEG,
        twist_max_angle: 15.0 * DEG,
        swing_motor_state: MotorState::Velocity,
        swing_motor_settings: MotorSettings::with_limits(SpringSettings::default(), 0.0, 20.0),
        target_angular_velocity: Vec3::new(0.0, 5.0, 5.0),
        ..SwingTwistJointDef::default()
    };
    let j = h.create_swing_twist_joint(a, b, &def)?;
    step_n(&mut h, 120);
    let (qs, _, _) = h.joint_swing_twist_x(j, MATH)?;
    let ay = 2.0 * DetMath::atan2(MATH, qs.v.y, qs.s) / DEG;
    let az = 2.0 * DetMath::atan2(MATH, qs.v.z, qs.s) / DEG;
    println!("pyramid corner: ay={ay:.2} deg (max 35), az={az:.2} deg (max 20)");
    assert!(ay > 33.0 && ay <= 36.0, "pyramid ay={ay}");
    assert!(az > 18.0 && az <= 21.0, "pyramid az={az}");

    // 2. ConeJoint under 50 m/s hit at JOINT_HEAVY.
    let mut hc = JointHarness::new(GRAVITY, JointProfile::JOINT_HEAVY.substeps, Mode::Strict);
    let ca = hc.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let cb = hc.create_body(&HarnessBodyDef::solid_box(
        Vec3::new(0.5, 0.0, 0.0),
        Vec3::new(0.5, 0.05, 0.05),
        1.0,
    ))?;
    let cone_lim = 30.0 * DEG;
    let cj = hc.create_cone_joint(
        ca,
        cb,
        &ConeJointDef {
            base: JointProfile::JOINT_HEAVY.apply_to(base(Vec3::ZERO, Vec3::new(-0.5, 0.0, 0.0))),
            half_cone_angle: cone_lim,
        },
    )?;
    assert_eq!(hc.joint_type(cj)?, JointType::Cone);
    step_n(&mut hc, 30);
    hc.set_linear_velocity(cb, Vec3::new(0.0, 50.0, 0.0))?;
    let mut late_cone_deg = 0.0f32;
    let mut peak_cone_deg = 0.0f32;
    let mut observations = 0;
    for step in 0..240 {
        hc.step_observed(DT, MATH, |joints, states| {
            let rel = ff_substep_relative(joints.get(cj).expect("live cone"), states);
            let axis = rel.rotate(Vec3::X);
            let theta = DetMath::atan2(MATH, Vec3::X.cross(axis).length(), Vec3::X.dot(axis));
            peak_cone_deg = det_max(peak_cone_deg, det_max(0.0, theta - cone_lim) / DEG);
            observations += 1;
        });
        let (fa, fb) = hc.joint_frames(cj)?;
        let tx_a = fa.q.rotate(Vec3::X);
        let tx_b = fb.q.rotate(Vec3::X);
        let theta = DetMath::atan2(MATH, tx_a.cross(tx_b).length(), tx_a.dot(tx_b));
        peak_cone_deg = det_max(peak_cone_deg, det_max(0.0, theta - cone_lim) / DEG);
        if step >= 15 {
            late_cone_deg = det_max(late_cone_deg, det_max(0.0, theta - cone_lim) / DEG);
        }
    }
    assert_eq!(observations, 240 * JointProfile::JOINT_HEAVY.substeps);
    println!(
        "ConeJoint 50 m/s hit (JOINT_HEAVY): peak excess={peak_cone_deg:.9}, late excess={late_cone_deg:.9} deg"
    );
    assert!(
        (peak_cone_deg - 1.621_542).abs() * DEG <= IMPACT_SWING_ROUNDING_RAD,
        "ConeJoint peak excess {peak_cone_deg} deg differs from the compliant reference"
    );
    assert!(late_cone_deg <= 1.0, "ConeJoint late excess {late_cone_deg} deg");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Acceptance 2: SixDOF (D6) per-axis locked/limited/free & analytic spring-damper response

#[test]
fn acceptance_2_six_dof_each_axis_locked_limited_free() -> R {
    // Helper: lock all 6 axes, then override `axis` as locked, limited, or free.
    for axis in SixDofAxis::ALL {
        // --- LOCKED ---
        {
            let mut h = JointHarness::new(Vec3::ZERO, 6, Mode::Strict);
            let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
            let mut b_def = small_box(Vec3::ZERO);
            if axis.is_translation() {
                b_def.linear_velocity = match axis {
                    SixDofAxis::TranslationX => Vec3::new(3.0, 0.0, 0.0),
                    SixDofAxis::TranslationY => Vec3::new(0.0, 3.0, 0.0),
                    SixDofAxis::TranslationZ => Vec3::new(0.0, 0.0, 3.0),
                    _ => Vec3::ZERO,
                };
            } else {
                b_def.angular_velocity = match axis {
                    SixDofAxis::RotationX => Vec3::new(4.0, 0.0, 0.0),
                    SixDofAxis::RotationY => Vec3::new(0.0, 4.0, 0.0),
                    SixDofAxis::RotationZ => Vec3::new(0.0, 0.0, 4.0),
                    _ => Vec3::ZERO,
                };
            }
            let b = h.create_body(&b_def)?;
            let mut def = SixDofJointDef {
                base: JointProfile::JOINT_HEAVY.apply_to(JointDef::default()),
                ..SixDofJointDef::default()
            };
            // Make all axes free except `axis`, which is locked at 0.
            def.make_fixed_axis(axis);
            let j = h.create_six_dof_joint(a, b, &def)?;
            step_n(&mut h, 180);
            let err = if axis.is_translation() {
                h.joint_translation_in_frame_a(j)?.get(axis.index()).abs()
            } else {
                let (qs, _, tw) = h.joint_swing_twist_x(j, MATH)?;
                match axis {
                    SixDofAxis::RotationX => tw.abs(),
                    SixDofAxis::RotationY => (2.0 * DetMath::atan2(MATH, qs.v.y, qs.s)).abs(),
                    SixDofAxis::RotationZ => (2.0 * DetMath::atan2(MATH, qs.v.z, qs.s)).abs(),
                    _ => 0.0,
                }
            };
            println!("SixDOF {axis:?} locked settled error: {err:.3e}");
            assert!(err < 1.0e-3, "SixDOF {axis:?} locked error {err}");
        }

        // --- LIMITED ---
        {
            for &sign in &[-1.0f32, 1.0f32] {
                let mut h = JointHarness::new(Vec3::ZERO, 6, Mode::Strict);
                let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
                let b = h.create_body(&small_box(Vec3::ZERO))?;
                let (lo, hi) = if axis.is_translation() {
                    (-0.25, 0.4)
                } else {
                    (-0.35, 0.45)
                };
                let mut def = SixDofJointDef {
                    base: JointProfile::JOINT_HEAVY.apply_to(JointDef::default()),
                    swing_type: SwingType::Pyramid,
                    ..SixDofJointDef::default()
                };
                for other in SixDofAxis::ALL {
                    def.make_fixed_axis(other);
                }
                def.set_limited_axis(axis, lo, hi);
                // Drive gently into the limit with a capped velocity motor so it pushes against the stop.
                def.motor_state[axis.index()] = MotorState::Velocity;
                def.motor_settings[axis.index()].set_force_limit(10.0);
                def.motor_settings[axis.index()].set_torque_limit(2.0);
                if axis.is_translation() {
                    let mut v = [0.0; 3];
                    v[axis.index()] = sign * 2.0;
                    def.target_velocity = Vec3::new(v[0], v[1], v[2]);
                } else {
                    let mut w = [0.0; 3];
                    w[axis.index() - 3] = sign * 3.0;
                    def.target_angular_velocity = Vec3::new(w[0], w[1], w[2]);
                }
                let j = h.create_six_dof_joint(a, b, &def)?;
                step_n(&mut h, 180);
                let val = if axis.is_translation() {
                    h.joint_translation_in_frame_a(j)?.get(axis.index())
                } else {
                    let (qs, _, tw) = h.joint_swing_twist_x(j, MATH)?;
                    match axis {
                        SixDofAxis::RotationX => tw,
                        SixDofAxis::RotationY => 2.0 * DetMath::atan2(MATH, qs.v.y, qs.s),
                        SixDofAxis::RotationZ => 2.0 * DetMath::atan2(MATH, qs.v.z, qs.s),
                        _ => 0.0,
                    }
                };
                let target_bound = if sign > 0.0 { hi } else { lo };
                let err = (val - target_bound).abs();
                println!(
                    "SixDOF {axis:?} limited (sign={sign:+.0}): val={val:.5} bound={target_bound:.5} err={err:.3e}"
                );
                assert!(
                    err < 1.0e-3,
                    "SixDOF {axis:?} limited err {err} (val={val}, bound={target_bound})"
                );
            }
        }

        // --- FREE ---
        {
            let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
            let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
            let mut b_def = small_box(Vec3::ZERO);
            if axis.is_translation() {
                let mut v = [0.0; 3];
                v[axis.index()] = 2.0;
                b_def.linear_velocity = Vec3::new(v[0], v[1], v[2]);
            } else {
                let mut w = [0.0; 3];
                w[axis.index() - 3] = 2.0;
                b_def.angular_velocity = Vec3::new(w[0], w[1], w[2]);
            }
            let b = h.create_body(&b_def)?;
            let mut def = SixDofJointDef::default();
            for other in SixDofAxis::ALL {
                if other != axis {
                    def.make_fixed_axis(other);
                }
            }
            let j = h.create_six_dof_joint(a, b, &def)?;
            step_n(&mut h, 60);
            let moved = if axis.is_translation() {
                h.joint_translation_in_frame_a(j)?.get(axis.index())
            } else {
                h.angular_velocity(b)?.get(axis.index() - 3)
            };
            assert!(
                (moved - 2.0).abs() < 1.0e-3,
                "SixDOF {axis:?} free did not move freely: {moved}"
            );
        }
    }
    Ok(())
}

#[test]
fn acceptance_2_six_dof_position_drives_match_analytic_spring_damper() -> R {
    let hz = 2.0f32;
    let omega = 2.0 * PI * hz;

    // 1. Linear position drive across underdamped (0.3), critically damped (1.0), overdamped (1.5),
    //    testing all three SpringMode variants!
    let modes_and_zetas = [
        ("FreqAndDamp z=0.3", SpringMode::FrequencyAndDamping, 0.3f32),
        ("StiffAndDamp z=0.3", SpringMode::StiffnessAndDamping, 0.3f32),
        (
            "MassNorm z=0.3",
            SpringMode::MassNormalizedStiffnessAndDamping,
            0.3f32,
        ),
        ("FreqAndDamp z=1.0", SpringMode::FrequencyAndDamping, 1.0f32),
        ("StiffAndDamp z=1.5", SpringMode::StiffnessAndDamping, 1.5f32),
    ];

    for (label, mode, zeta) in modes_and_zetas {
        let mass = 2.5f32;
        let x0 = 1.0f32;
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&HarnessBodyDef::solid_box(
            Vec3::new(x0, 0.0, 0.0),
            Vec3::new(0.1, 0.1, 0.1),
            mass,
        ))?;
        let spring = match mode {
            SpringMode::FrequencyAndDamping => SpringSettings::frequency_and_damping(hz, zeta),
            SpringMode::StiffnessAndDamping => {
                SpringSettings::stiffness_and_damping(mass * omega * omega, 2.0 * mass * zeta * omega)
            }
            SpringMode::MassNormalizedStiffnessAndDamping => {
                SpringSettings::mass_normalized(omega * omega, 2.0 * zeta * omega)
            }
        };
        let mut def = SixDofJointDef::default();
        for axis in SixDofAxis::ALL {
            if axis != SixDofAxis::TranslationX {
                def.make_fixed_axis(axis);
            }
        }
        def.motor_state[0] = MotorState::Position;
        def.motor_settings[0] = MotorSettings {
            spring,
            ..MotorSettings::default()
        };
        def.target_position = Vec3::ZERO;
        let j = h.create_six_dof_joint(a, b, &def)?;

        let mut max_err = 0.0f32;
        for step in 1..=120 {
            h.step(DT, MATH);
            let t = step as f32 * DT;
            let got = h.joint_translation_in_frame_a(j)?.x;
            let want = analytic_damped_spring(x0, hz, zeta, t);
            max_err = det_max(max_err, (got - want).abs() / x0.abs());
        }
        println!(
            "SixDOF linear drive {label}: max normalized error = {:.2} %",
            100.0 * max_err
        );
        assert!(
            max_err < 0.05,
            "SixDOF linear drive {label} exceeded 5%: {:.2} %",
            100.0 * max_err
        );
    }

    // 2. Angular position drive matching analytic damped spring-damper (using StiffnessAndDamping).
    let mass = 1.5f32;
    let half = Vec3::new(0.2, 0.2, 0.2);
    let i_xx = mass / 12.0 * (4.0 * half.y * half.y + 4.0 * half.z * half.z);
    let theta0 = 0.8f32;
    let zeta = 0.4f32;
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let (s, c) = DetMath::sin_cos(MATH, 0.5 * theta0);
    let b = h.create_body(&HarnessBodyDef {
        rotation: Quaternion::new(Vec3::new(s, 0.0, 0.0), c),
        ..HarnessBodyDef::solid_box(Vec3::ZERO, half, mass)
    })?;
    let mut def = SixDofJointDef::default();
    for axis in SixDofAxis::ALL {
        if axis != SixDofAxis::RotationX {
            def.make_fixed_axis(axis);
        }
    }
    def.motor_state[3] = MotorState::Position;
    def.motor_settings[3] = MotorSettings {
        spring: SpringSettings::stiffness_and_damping(i_xx * omega * omega, 2.0 * i_xx * zeta * omega),
        ..MotorSettings::default()
    };
    def.target_orientation = Quaternion::IDENTITY;
    let j = h.create_six_dof_joint(a, b, &def)?;

    let mut max_err = 0.0f32;
    for step in 1..=120 {
        h.step(DT, MATH);
        let t = step as f32 * DT;
        let (_, _, got) = h.joint_swing_twist_x(j, MATH)?;
        let want = analytic_damped_spring(theta0, hz, zeta, t);
        max_err = det_max(max_err, (got - want).abs() / theta0.abs());
    }
    println!(
        "SixDOF angular drive (StiffAndDamp z=0.4): max normalized error = {:.2} %",
        100.0 * max_err
    );
    assert!(
        max_err < 0.05,
        "SixDOF angular drive exceeded 5%: {:.2} %",
        100.0 * max_err
    );

    // 3. Soft translation limit settles at exact static equilibrium x = limit_max + m*g / k.
    let mut hs = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let sa = hs.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let sb = hs.create_body(&HarnessBodyDef::solid_box(
        Vec3::ZERO,
        Vec3::new(0.1, 0.1, 0.1),
        2.0,
    ))?;
    let mut sdef = SixDofJointDef::default();
    for axis in SixDofAxis::ALL {
        if axis != SixDofAxis::TranslationY {
            sdef.make_fixed_axis(axis);
        }
    }
    sdef.set_limited_axis(SixDofAxis::TranslationY, -0.5, 0.5);
    // k = 200 N/m, c = 25 N*s/m; weight = 2 * 10 = 20 N -> sag past -0.5 by 20 / 200 = 0.1 m -> y = -0.6 m.
    sdef.limits_spring_settings[1] = SpringSettings::stiffness_and_damping(200.0, 25.0);
    let sj = hs.create_six_dof_joint(sa, sb, &sdef)?;
    step_n(&mut hs, 240);
    let y = hs.joint_translation_in_frame_a(sj)?.y;
    println!("SixDOF soft translation limit equilibrium: y={y:.5} (analytic -0.60000)");
    assert!((y - (-0.6)).abs() < 0.005, "soft limit equilibrium {y}");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Acceptance 3: Motors converge (velocity, position, PositionAndVelocity) and respect force limits

#[test]
fn acceptance_3_motors_converge_and_respect_force_torque_limits() -> R {
    // 1. SixDOF linear velocity motor with strict symmetric force limit.
    {
        let mass = 2.0f32;
        let max_force = 6.0f32; // max accel = 3.0 m/s^2 -> takes 2.0 s to reach 6.0 m/s.
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&HarnessBodyDef::solid_box(
            Vec3::ZERO,
            Vec3::new(0.1, 0.1, 0.1),
            mass,
        ))?;
        let mut def = SixDofJointDef::default();
        for axis in SixDofAxis::ALL {
            if axis != SixDofAxis::TranslationX {
                def.make_fixed_axis(axis);
            }
        }
        def.motor_state[0] = MotorState::Velocity;
        def.motor_settings[0].set_force_limit(max_force);
        def.target_velocity = Vec3::new(6.0, 0.0, 0.0);
        let j = h.create_six_dof_joint(a, b, &def)?;

        let mut prev_vx = 0.0f32;
        let mut peak_force = 0.0f32;
        for step in 1..=180 {
            h.step(DT, MATH);
            let vx = h.linear_velocity(b)?.x;
            let force = mass * (vx - prev_vx) / DT;
            peak_force = det_max(peak_force, force.abs());
            assert!(
                force <= max_force + 1.0e-3,
                "step {step}: force {force} exceeded limit {max_force}"
            );
            let (rx_f, _) = h.joint_reaction(j, DT)?;
            assert!(
                rx_f <= max_force + 1.0e-2,
                "step {step}: reaction {rx_f} exceeded limit {max_force}"
            );
            // At t = 1.0 s (step 60), body should be at ~3.0 m/s (force-limited linear ramp).
            if step == 60 {
                assert!((vx - 3.0).abs() < 0.05, "1s ramp vx={vx} vs 3.0");
            }
            prev_vx = vx;
        }
        let final_vx = h.linear_velocity(b)?.x;
        println!(
            "SixDOF linear velocity motor: final vx={final_vx:.4} (6.0), peak_force={peak_force:.3} N (cap {max_force})"
        );
        assert!((final_vx - 6.0).abs() < 1.0e-2, "final vx={final_vx}");
    }

    // 2. Asymmetric force limit: push only ([0, +4] N), cannot pull backward.
    {
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&small_box(Vec3::ZERO))?;
        let mut def = SixDofJointDef::default();
        for axis in SixDofAxis::ALL {
            if axis != SixDofAxis::TranslationX {
                def.make_fixed_axis(axis);
            }
        }
        def.motor_state[0] = MotorState::Velocity;
        def.motor_settings[0].set_force_limits(0.0, 4.0);
        def.target_velocity = Vec3::new(-5.0, 0.0, 0.0); // asks for negative force (blocked!)
        h.create_six_dof_joint(a, b, &def)?;
        step_n(&mut h, 60);
        assert!(
            h.linear_velocity(b)?.x.abs() < 1.0e-5,
            "asymmetric motor pulled negatively: {}",
            h.linear_velocity(b)?.x
        );
    }

    // 3. SwingTwist angular velocity + position motors + torque limit.
    {
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&small_box(Vec3::ZERO))?;
        let target_q = part::euler_xyz_to_quat(Vec3::new(0.4, 0.3, -0.25), MATH);
        let max_torque = 0.5f32;
        let def = SwingTwistJointDef {
            plane_half_cone_angle: 60.0 * DEG,
            normal_half_cone_angle: 60.0 * DEG,
            twist_min_angle: -60.0 * DEG,
            twist_max_angle: 60.0 * DEG,
            swing_motor_state: MotorState::Position,
            twist_motor_state: MotorState::Position,
            swing_motor_settings: MotorSettings::with_limits(
                SpringSettings::frequency_and_damping(4.0, 1.0),
                0.0,
                max_torque,
            ),
            twist_motor_settings: MotorSettings::with_limits(
                SpringSettings::frequency_and_damping(4.0, 1.0),
                0.0,
                max_torque,
            ),
            target_orientation: target_q,
            ..SwingTwistJointDef::default()
        };
        let j = h.create_swing_twist_joint(a, b, &def)?;
        let mut peak_torque = 0.0f32;
        for _ in 0..240 {
            h.step(DT, MATH);
            let JointKind::SwingTwist(joint) = &h.joints.get(j)?.kind else {
                panic!("wrong joint kind")
            };
            for row in [joint.motor_x, joint.motor_y, joint.motor_z] {
                ff_assert_impulse(row.total_lambda, -max_torque, max_torque, DT / 4.0);
            }
            let (_, tq) = h.joint_reaction(j, DT)?;
            peak_torque = det_max(peak_torque, tq);
            // 3 orthogonal axes each capped at max_torque => Euclidean norm <= sqrt(3) * max_torque.
            assert!(
                tq <= sqrt(3.0) * max_torque + 1.0e-2,
                "SwingTwist motor torque {tq} exceeded cap"
            );
        }
        let rel = h.joint_relative_rotation(j)?;
        let dot = super::dot_quat(rel, target_q).abs();
        let angle_err = 2.0 * DetMath::acos(MATH, det_clamp(dot, 0.0, 1.0));
        println!(
            "SwingTwist position motor: final angle_err={angle_err:.4} rad, peak_torque={peak_torque:.3} N*m"
        );
        assert!(angle_err < 5.0e-3, "SwingTwist position motor err {angle_err}");

        // Switch to angular velocity motor and verify convergence.
        h.set_swing_twist_motor_state(j, MotorState::Off, MotorState::Velocity)?;
        h.set_swing_twist_target_angular_velocity(j, Vec3::new(-3.0, 0.0, 0.0))?;
        for _ in 0..30 {
            h.step_observed(DT, MATH, |joints, _| {
                let JointKind::SwingTwist(joint) = &joints.get(j).expect("live joint").kind else {
                    panic!("wrong joint kind")
                };
                ff_assert_impulse(joint.motor_x.total_lambda, -max_torque, max_torque, DT / 4.0);
                assert_eq!(joint.motor_y.total_lambda, 0.0);
                assert_eq!(joint.motor_z.total_lambda, 0.0);
            });
        }
        let w = h.angular_velocity(b)?;
        let (_, fb) = h.joint_frames(j)?;
        let twist_rate = w.dot(fb.q.rotate(Vec3::X));
        println!("SwingTwist twist velocity motor: twist_rate={twist_rate:.4} (-3.0)");
        assert!((twist_rate - (-3.0)).abs() < 0.05, "twist rate {twist_rate}");
    }

    // 4. SixDOF PositionAndVelocity drive tracking a constant-speed moving target.
    {
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&small_box(Vec3::ZERO))?;
        let mut def = SixDofJointDef::default();
        for axis in SixDofAxis::ALL {
            if axis != SixDofAxis::TranslationX {
                def.make_fixed_axis(axis);
            }
        }
        def.motor_state[0] = MotorState::PositionAndVelocity;
        def.motor_settings[0] = MotorSettings::new(4.0, 1.0);
        def.target_velocity = Vec3::new(2.0, 0.0, 0.0);
        let j = h.create_six_dof_joint(a, b, &def)?;
        for step in 1..=120 {
            let t = step as f32 * DT;
            h.set_six_dof_target_position(j, Vec3::new(2.0 * t, 0.0, 0.0))?;
            h.step(DT, MATH);
        }
        let x = h.joint_translation_in_frame_a(j)?.x;
        let vx = h.linear_velocity(b)?.x;
        println!("SixDOF PositionAndVelocity tracking: x={x:.4} (4.0), vx={vx:.4} (2.0)");
        assert!((x - 4.0).abs() < 0.05 && (vx - 2.0).abs() < 0.05);
    }

    // 5. Passive friction brings spinning body to rest without motor.
    {
        let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
        let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let b = h.create_body(&HarnessBodyDef {
            angular_velocity: Vec3::new(10.0, 0.0, 0.0),
            ..small_box(Vec3::ZERO)
        })?;
        let mut def = SixDofJointDef::default();
        for axis in SixDofAxis::ALL {
            if axis != SixDofAxis::RotationX {
                def.make_fixed_axis(axis);
            }
        }
        def.max_friction[3] = 0.2;
        h.create_six_dof_joint(a, b, &def)?;
        step_n(&mut h, 60);
        let wx = h.angular_velocity(b)?.x.abs();
        assert!(wx < 1.0e-3, "friction did not stop spin: {wx}");
    }

    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Validation & threshold events on new joint types

#[test]
fn s5b_validation_and_threshold_events() -> R {
    let mut h = JointHarness::new(GRAVITY, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&small_box(Vec3::new(0.0, -1.0, 0.0)))?;
    let non_unit = Quaternion::new(Vec3::new(0.0, 0.0, 0.5), 1.5);

    // Invalid Cone defs.
    assert_eq!(
        h.create_cone_joint(
            a,
            b,
            &ConeJointDef {
                half_cone_angle: -0.1,
                ..ConeJointDef::default()
            }
        ),
        Err(JointError::InvalidDef)
    );
    assert_eq!(
        h.create_cone_joint(
            a,
            b,
            &ConeJointDef {
                half_cone_angle: PI + 0.1,
                ..ConeJointDef::default()
            }
        ),
        Err(JointError::InvalidDef)
    );

    // Invalid SwingTwist defs.
    assert_eq!(
        h.create_swing_twist_joint(
            a,
            b,
            &SwingTwistJointDef {
                target_orientation: non_unit,
                ..SwingTwistJointDef::default()
            }
        ),
        Err(JointError::InvalidDef)
    );
    assert_eq!(
        h.create_swing_twist_joint(
            a,
            b,
            &SwingTwistJointDef {
                twist_min_angle: 0.5,
                twist_max_angle: -0.5,
                ..SwingTwistJointDef::default()
            }
        ),
        Err(JointError::InvalidDef)
    );

    // Invalid SixDOF defs.
    let mut bad_d6 = SixDofJointDef::default();
    bad_d6.motor_settings[0].min_force_limit = 5.0;
    bad_d6.motor_settings[0].max_force_limit = 1.0;
    assert_eq!(h.create_six_dof_joint(a, b, &bad_d6), Err(JointError::InvalidDef));
    assert_eq!(
        h.create_six_dof_joint(
            a,
            b,
            &SixDofJointDef {
                target_orientation: non_unit,
                ..SixDofJointDef::default()
            }
        ),
        Err(JointError::InvalidDef)
    );

    // Valid hanging SixDOF joint fires force threshold event (weight = 10 N > 5 N).
    let mut hang = SixDofJointDef {
        base: JointDef {
            force_threshold: 5.0,
            user_data: 777,
            ..base(Vec3::ZERO, Vec3::new(0.0, 1.0, 0.0))
        },
        ..SixDofJointDef::default()
    };
    hang.make_fixed_axis(SixDofAxis::TranslationX);
    hang.make_fixed_axis(SixDofAxis::TranslationY);
    hang.make_fixed_axis(SixDofAxis::TranslationZ);
    let j = h.create_six_dof_joint(a, b, &hang)?;
    step_n(&mut h, 30);
    assert_eq!(h.joint_events().len(), 1);
    assert_eq!(h.joint_events()[0].joint_id, j);
    assert_eq!(h.joint_events()[0].user_data, 777);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Acceptance 4: 600-step Strict golden covering every new joint type, Fast == Strict, save/restore

/// 600-step scene with every new S5b joint kind, swing type, limit mode, friction, and motor mode.
fn s5b_all_new_joints_scene(mode: Mode) -> Result<JointHarness, JointError> {
    let mut h = JointHarness::new(GRAVITY, 4, mode);
    let ground = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;

    // Chain 1: Cone + SwingTwist (elliptical cone + friction) + SwingTwist (pyramid + motors).
    let b0 = h.create_body(&HarnessBodyDef {
        angular_velocity: Vec3::new(1.2, -0.5, 0.8),
        ..HarnessBodyDef::solid_box(Vec3::new(0.5, 0.0, 0.0), Vec3::new(0.4, 0.08, 0.08), 1.2)
    })?;
    let b1 = h.create_body(&HarnessBodyDef {
        linear_velocity: Vec3::new(0.0, 0.0, 1.5),
        angular_velocity: Vec3::new(-2.0, 0.6, -0.4),
        ..HarnessBodyDef::solid_box(Vec3::new(1.5, 0.0, 0.0), Vec3::new(0.4, 0.08, 0.08), 1.0)
    })?;
    let b2 = h.create_body(&HarnessBodyDef {
        angular_velocity: Vec3::new(0.5, 1.0, -0.8),
        ..HarnessBodyDef::solid_box(Vec3::new(2.5, 0.0, 0.0), Vec3::new(0.4, 0.08, 0.08), 0.9)
    })?;

    // 1. ConeJoint
    h.create_cone_joint(
        ground,
        b0,
        &ConeJointDef {
            base: base(Vec3::ZERO, Vec3::new(-0.5, 0.0, 0.0)),
            half_cone_angle: 35.0 * DEG,
        },
    )?;

    // 2. SwingTwistJoint (elliptical Cone + passive friction)
    h.create_swing_twist_joint(
        b0,
        b1,
        &SwingTwistJointDef {
            base: base(Vec3::new(0.5, 0.0, 0.0), Vec3::new(-0.5, 0.0, 0.0)),
            swing_type: SwingType::Cone,
            plane_half_cone_angle: 40.0 * DEG,
            normal_half_cone_angle: 20.0 * DEG,
            twist_min_angle: -30.0 * DEG,
            twist_max_angle: 45.0 * DEG,
            max_friction_torque: 0.15,
            ..SwingTwistJointDef::default()
        },
    )?;

    // 3. SwingTwistJoint (Pyramid + position swing motor + velocity twist motor)
    let st_target = part::euler_xyz_to_quat(Vec3::new(0.0, 0.25, -0.15), MATH);
    h.create_swing_twist_joint(
        b1,
        b2,
        &SwingTwistJointDef {
            base: base(Vec3::new(0.5, 0.0, 0.0), Vec3::new(-0.5, 0.0, 0.0)),
            swing_type: SwingType::Pyramid,
            plane_half_cone_angle: 35.0 * DEG,
            normal_half_cone_angle: 25.0 * DEG,
            twist_min_angle: -50.0 * DEG,
            twist_max_angle: 50.0 * DEG,
            swing_motor_state: MotorState::Position,
            twist_motor_state: MotorState::Velocity,
            swing_motor_settings: MotorSettings::with_limits(
                SpringSettings::frequency_and_damping(3.0, 0.8),
                0.0,
                4.0,
            ),
            twist_motor_settings: MotorSettings::with_limits(SpringSettings::default(), 0.0, 2.0),
            target_angular_velocity: Vec3::new(2.0, 0.0, 0.0),
            target_orientation: st_target,
            ..SwingTwistJointDef::default()
        },
    )?;

    // Chain 2: Three SixDof (D6) joints covering mixed locked/limited/free, soft limits,
    // StiffnessAndDamping, MassNormalizedStiffnessAndDamping, and all motor states.
    let anchor2 = h.create_body(&HarnessBodyDef::fixed(Vec3::new(0.0, 0.0, 2.0)))?;
    let d0 = h.create_body(&HarnessBodyDef {
        linear_velocity: Vec3::new(0.5, -1.0, 0.3),
        ..small_box(Vec3::new(0.0, -0.5, 2.0))
    })?;
    let d1 = h.create_body(&HarnessBodyDef {
        angular_velocity: Vec3::new(0.4, -0.7, 0.9),
        ..small_box(Vec3::new(0.0, -1.5, 2.0))
    })?;
    let d2 = h.create_body(&HarnessBodyDef {
        linear_velocity: Vec3::new(-0.3, 0.2, 0.4),
        ..small_box(Vec3::new(0.0, -2.5, 2.0))
    })?;

    // 4. SixDof: X locked, Y limited with StiffnessAndDamping soft spring, Z free with Position motor,
    //    RotX limited, RotY/RotZ elliptical cone with 2-axis swing position drive.
    let mut d6_a = SixDofJointDef {
        base: base(Vec3::new(0.0, -0.25, 0.0), Vec3::new(0.0, 0.25, 0.0)),
        swing_type: SwingType::Cone,
        target_position: Vec3::new(0.0, 0.0, 0.3),
        target_orientation: part::euler_xyz_to_quat(Vec3::new(0.0, 0.2, -0.15), MATH),
        ..SixDofJointDef::default()
    };
    d6_a.make_fixed_axis(SixDofAxis::TranslationX);
    d6_a.set_limited_axis(SixDofAxis::TranslationY, -0.4, 0.2);
    d6_a.limits_spring_settings[1] = SpringSettings::stiffness_and_damping(120.0, 12.0);
    d6_a.make_free_axis(SixDofAxis::TranslationZ);
    d6_a.motor_state[2] = MotorState::Position;
    d6_a.motor_settings[2] =
        MotorSettings::with_limits(SpringSettings::mass_normalized(40.0, 6.0), 15.0, 0.0);
    d6_a.set_limited_axis(SixDofAxis::RotationX, -0.5, 0.5);
    d6_a.set_limited_axis(SixDofAxis::RotationY, -0.6, 0.6);
    d6_a.set_limited_axis(SixDofAxis::RotationZ, -0.35, 0.35);
    d6_a.motor_state[4] = MotorState::Position;
    d6_a.motor_state[5] = MotorState::Position;
    d6_a.motor_settings[4].set_torque_limit(5.0);
    d6_a.motor_settings[5].set_torque_limit(5.0);
    d6_a.max_friction[3] = 0.1;
    h.create_six_dof_joint(anchor2, d0, &d6_a)?;

    // 5. SixDof: all 3 translation fixed (PointPart), rotation Y locked / Z limited / X velocity motor.
    let mut d6_b = SixDofJointDef {
        base: base(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0)),
        target_angular_velocity: Vec3::new(1.5, 0.0, 0.0),
        ..SixDofJointDef::default()
    };
    d6_b.make_fixed_axis(SixDofAxis::TranslationX);
    d6_b.make_fixed_axis(SixDofAxis::TranslationY);
    d6_b.make_fixed_axis(SixDofAxis::TranslationZ);
    d6_b.make_free_axis(SixDofAxis::RotationX);
    d6_b.make_fixed_axis(SixDofAxis::RotationY);
    d6_b.set_limited_axis(SixDofAxis::RotationZ, -0.4, 0.4);
    d6_b.motor_state[3] = MotorState::Velocity;
    d6_b.motor_settings[3].set_torque_limit(1.5);
    h.create_six_dof_joint(d0, d1, &d6_b)?;

    // 6. SixDof: cone sanitization locks X/Y and limits Z; linear PositionAndVelocity drive + friction.
    let mut d6_c = SixDofJointDef {
        base: base(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0)),
        target_position: Vec3::new(0.2, 0.0, 0.0),
        target_velocity: Vec3::new(0.5, 0.0, 0.0),
        ..SixDofJointDef::default()
    };
    d6_c.set_limited_axis(SixDofAxis::TranslationX, -0.6, 0.6);
    d6_c.make_fixed_axis(SixDofAxis::TranslationY);
    d6_c.set_limited_axis(SixDofAxis::TranslationZ, -0.3, 0.3);
    d6_c.set_limited_axis(SixDofAxis::RotationX, 0.1, 0.1);
    d6_c.set_limited_axis(SixDofAxis::RotationY, -0.1, -0.1);
    d6_c.set_limited_axis(SixDofAxis::RotationZ, 0.05, 0.05);
    d6_c.motor_state[0] = MotorState::PositionAndVelocity;
    d6_c.motor_settings[0] =
        MotorSettings::with_limits(SpringSettings::frequency_and_damping(2.5, 0.7), 10.0, 0.0);
    d6_c.max_friction[2] = 0.5;
    h.create_six_dof_joint(d1, d2, &d6_c)?;

    Ok(h)
}

/// Pinned Strict golden hash of [`s5b_all_new_joints_scene`] after 600 steps.
const S5B_ALL_NEW_JOINTS_600: u64 = 0xa33b_807d_9fcd_3c39;

#[test]
fn s5b_all_new_joints_strict_golden_600() -> R {
    let mut strict = s5b_all_new_joints_scene(Mode::Strict)?;
    let mut fast = s5b_all_new_joints_scene(Mode::Fast)?;
    let mut again = s5b_all_new_joints_scene(Mode::Strict)?;

    assert_eq!(strict.state_hash(), fast.state_hash(), "initial Fast != Strict");
    let mut saved: Option<(Vec<u8>, u64)> = None;

    for step in 0..600 {
        strict.step(DT, MATH);
        fast.step(DT, MATH);
        again.step(DT, MATH);
        let s = strict.state_hash();
        assert_eq!(s, fast.state_hash(), "Fast differs from Strict at step {step}");
        assert_eq!(s, again.state_hash(), "two Strict runs differ at step {step}");
        if step == 249 {
            saved = Some((to_bytes(&strict).expect("save snapshot"), s));
        }
    }

    let hash = strict.state_hash();
    println!("PLATFORM LEGS: joint::tests_s5b::s5b_all_new_joints_strict_golden_600 hash={hash:#018x}");

    // Verify mid-run DetState save/restore reproduces exact hash immediately and after 350 more steps.
    let (bytes, mid_hash) = saved.expect("saved at step 249");
    let mut restored: JointHarness = from_bytes(&bytes, DetReadLimits::DEFAULT).expect("load snapshot");
    assert_eq!(restored.state_hash(), mid_hash, "restored mid-run hash mismatch");
    step_n(&mut restored, 350);
    assert_eq!(restored.state_hash(), hash, "restored end hash mismatch");

    assert_eq!(hash, S5B_ALL_NEW_JOINTS_600, "golden moved: {hash:#018x}");
    Ok(())
}

fn ff_context() -> JointContext<'static> {
    JointContext {
        h: DT / 6.0,
        inv_h: 6.0 / DT,
        enable_warm_starting: false,
        math: MATH,
    }
}

#[test]
fn ff_locked_rotation_uses_current_anisotropic_mass() -> R {
    use crate::linalg::Mat3;
    use crate::solver::BodyState;
    let mut def = SixDofJointDef {
        swing_type: SwingType::Pyramid,
        ..SixDofJointDef::default()
    };
    for (axis, offset) in [
        (SixDofAxis::RotationX, 0.1),
        (SixDofAxis::RotationY, -0.1),
        (SixDofAxis::RotationZ, 0.05),
    ] {
        def.set_limited_axis(axis, offset, offset);
    }
    let mut joint = six_dof::SixDofJoint::from_def(&def)?;
    let p = Prep {
        inv_mass_b: 1.0,
        inv_i_b: Mat3::diagonal(1.0, 2.0, 3.0),
        frame_a: Transform::IDENTITY,
        frame_b: Transform::IDENTITY,
        ..Prep::default()
    };
    let ctx = ff_context();
    joint.prepare(&p, &ctx);
    let mut a = BodyState::IDENTITY;
    let mut b = BodyState {
        dq: part::euler_xyz_to_quat(Vec3::new(0.0, 0.0, PI / 4.0), MATH),
        w: Vec3::X,
        ..BodyState::IDENTITY
    };
    joint.solve(&p, &mut a, &mut b, &ctx, false);
    assert!(
        joint.rotation_euler.total_lambda.length() > 0.1,
        "fully locked branch was not exercised"
    );
    assert!(b.w.length() < 1.0e-6, "residual angular velocity {:?}", b.w);
    assert_eq!(a.w, Vec3::ZERO);
    Ok(())
}

#[test]
fn ff_twist_projection_preserves_near_antipode_twist() {
    for sign in [1.0, -1.0] {
        let q = Quaternion::new(Vec3::new(sign * 1.0e-18, sign, 0.0), sign * 1.0e-18);
        let (_, twist) = swing_twist_x(q);
        let projected = part::twist_about_axis(q, Vec3::X);
        assert!(
            (projected.v.x - twist.v.x).abs() < 1.0e-6,
            "{projected:?} != {twist:?}"
        );
        assert!((projected.s - twist.s).abs() < 1.0e-6);
        assert!((part::twist_angle_x(projected, MATH) - PI / 2.0).abs() < 1.0e-6);
    }
    let antipode = Quaternion::new(Vec3::Y, 0.0);
    assert_eq!(part::twist_about_axis(antipode, Vec3::X), Quaternion::IDENTITY);
    assert_eq!(swing_twist_x(antipode).1, Quaternion::IDENTITY);
}

#[test]
fn ff_target_and_limit_choose_same_nearest_endpoint() {
    let mut limits = part::SwingTwistPart::default();
    limits.set_limits((0.0, PI), (-PI, PI), (-PI, PI), MATH);
    for sign in [1.0, -1.0] {
        let twist = Quaternion::new(Vec3::new(-0.5 * sign, 0.0, 0.0), sqrt(0.75) * sign);
        let (_, clamped, _) = limits.clamp_swing_twist(Quaternion::IDENTITY, twist, MATH);
        assert!(
            part::twist_angle_x(clamped, MATH).abs() < 1.0e-6,
            "nearest endpoint is zero: {clamped:?}"
        );
    }
}

#[test]
fn ff_motor_exact_error_at_120_degrees() {
    let target = part::euler_xyz_to_quat(Vec3::new(2.0 * PI / 3.0, 0.0, 0.0), MATH);
    let error = part::relative_rotation_error(Quaternion::IDENTITY, target, 0b111, MATH);
    assert!((error.x + 2.0 * PI / 3.0).abs() < 1.0e-6);
    assert!(
        (error.x + 2.0 * target.v.x).abs() > 0.3,
        "exact angle differs from imaginary-part restoring error"
    );
}

#[test]
fn ff_motor_partial_mask_ignores_inactive_swing() {
    // An inactive swing must not attenuate the enabled twist motor's restoring angle.
    let twist = part::euler_xyz_to_quat(Vec3::new(0.6, 0.0, 0.0), MATH);
    let swing = part::euler_xyz_to_quat(Vec3::new(0.0, 1.1, -0.4), MATH);
    let mixed = swing.mul_quat(twist);
    let projected = part::relative_rotation_error(Quaternion::IDENTITY, mixed, 0b001, MATH);
    let extracted = part::twist_about_axis(mixed, Vec3::X);
    assert!((projected.x + part::twist_angle_x(extracted, MATH)).abs() < 1.0e-6);
    assert_eq!((projected.y, projected.z), (0.0, 0.0));
    let unprojected = part::relative_rotation_error(Quaternion::IDENTITY, mixed, 0b111, MATH);
    assert!((projected.x - unprojected.x).abs() > 0.01);
}

#[test]
fn ff_motor_half_turn_preserves_supplied_polarity() {
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        // Exactly orthogonal representatives retain the supplied target polarity (dot >= 0).
        for sign in [1.0, -1.0] {
            let target = Quaternion::new(axis.scale(sign), 0.0);
            let error = part::relative_rotation_error(Quaternion::IDENTITY, target, 0b111, MATH);
            assert!((error - axis.scale(-sign * PI)).length() < 1.0e-6);
        }
    }
}

fn ff_locked_scene(mode: Mode) -> Result<(JointHarness, JointId), JointError> {
    let mut h = JointHarness::new(Vec3::ZERO, 6, mode);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        rotation: part::euler_xyz_to_quat(Vec3::new(0.3, -0.25, 0.7), MATH),
        angular_velocity: Vec3::new(1.0, -2.0, 3.0),
        ..HarnessBodyDef::solid_box(Vec3::ZERO, Vec3::new(0.1, 0.4, 0.7), 2.0)
    })?;
    let mut def = SixDofJointDef {
        swing_type: SwingType::Pyramid,
        ..SixDofJointDef::default()
    };
    for (axis, offset) in [
        (SixDofAxis::RotationX, 0.1),
        (SixDofAxis::RotationY, -0.1),
        (SixDofAxis::RotationZ, 0.05),
    ] {
        def.set_limited_axis(axis, offset, offset);
    }
    let j = h.create_six_dof_joint(a, b, &def)?;
    Ok((h, j))
}

#[test]
fn ff_locked_pyramid_600_steps_restore_and_branch_coverage() -> R {
    let (mut strict, j) = ff_locked_scene(Mode::Strict)?;
    let (mut fast, _) = ff_locked_scene(Mode::Fast)?;
    strict.step(DT, MATH);
    fast.step(DT, MATH);
    assert_eq!(strict.state_hash(), fast.state_hash());
    let JointKind::SixDof(joint) = &strict.joints.get(j)?.kind else {
        panic!("wrong joint kind")
    };
    assert!(
        joint.rotation_euler.total_lambda.length() > 1.0e-5,
        "fully locked rotation row inactive"
    );
    assert_eq!(&joint.limit_min[3..], &[0.1, -0.1, 0.05]);
    assert_eq!(&joint.limit_max[3..], &[0.1, -0.1, 0.05]);
    let bytes = to_bytes(&strict).expect("save locked fixture");
    let mut restored: JointHarness =
        from_bytes(&bytes, DetReadLimits::DEFAULT).expect("restore locked fixture");
    assert_eq!(strict.state_hash(), restored.state_hash());
    // Fold every frame so the transient rotated-inertia response remains visible after settling.
    let mut trajectory = crate::hash::Mix::new(0x44365f4c4f434b53);
    trajectory.u64(strict.state_hash());
    for _ in 1..600 {
        strict.step(DT, MATH);
        fast.step(DT, MATH);
        restored.step(DT, MATH);
        assert_eq!(strict.state_hash(), fast.state_hash());
        assert_eq!(strict.state_hash(), restored.state_hash());
        trajectory.u64(strict.state_hash());
    }
    let target = part::euler_xyz_to_quat(Vec3::new(0.1, -0.1, 0.05), MATH);
    let error = part::relative_rotation_error(strict.joint_relative_rotation(j)?, target, 0b111, MATH);
    assert!(error.length() < 1.0e-4, "locked offset error {error:?}");
    let trajectory_hash = trajectory.finish();
    println!(
        "PLATFORM LEGS: ff_locked_pyramid_600 state={:#018x}, trajectory={trajectory_hash:#018x}",
        strict.state_hash()
    );
    assert_eq!(strict.state_hash(), 0x4cb8_ee0e_0097_0498);
    assert_eq!(trajectory_hash, 0xa2c8_5c9b_01cf_9e22);
    Ok(())
}

#[test]
fn ff_cone_sanitizes_nonzero_swing_locks() -> R {
    let mut def = SixDofJointDef::default();
    def.set_limited_axis(SixDofAxis::RotationY, -0.1, -0.1);
    def.set_limited_axis(SixDofAxis::RotationZ, 0.05, 0.05);
    let joint = six_dof::SixDofJoint::from_def(&def)?;
    assert_eq!((joint.limit_min[4], joint.limit_max[4]), (0.0, 0.0));
    assert_eq!((joint.limit_min[5], joint.limit_max[5]), (-0.05, 0.05));
    def.swing_type = SwingType::Pyramid;
    let joint = six_dof::SixDofJoint::from_def(&def)?;
    assert_eq!((joint.limit_min[4], joint.limit_max[4]), (-0.1, -0.1));
    assert_eq!((joint.limit_min[5], joint.limit_max[5]), (0.05, 0.05));
    Ok(())
}

fn ff_assert_impulse(value: f32, lo: f32, hi: f32, h: f32) {
    let tolerance = 8.0 * f32::EPSILON * h;
    assert!(
        value >= h * lo - tolerance && value <= h * hi + tolerance,
        "row impulse {value} outside [{}, {}]",
        h * lo,
        h * hi
    );
}

#[test]
fn ff_motor_and_friction_individual_caps_and_ramps() -> R {
    for swing_twist_joint in [false, true] {
        // Unit inertia makes velocity and friction ramps directly observable. Position drives use
        // the small-box inertia, so both asymmetric caps saturate and the target settles in this run.
        for axis in 0..3 {
            for state in [
                MotorState::Velocity,
                MotorState::Position,
                MotorState::PositionAndVelocity,
                MotorState::Off,
            ] {
                for sign in [1.0, -1.0] {
                    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
                    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
                    let mut body = small_box(Vec3::ZERO);
                    if !state.is_position() {
                        body.inertia = crate::linalg::Mat3::IDENTITY;
                    }
                    if state == MotorState::Off {
                        body.angular_velocity = [Vec3::X, Vec3::Y, Vec3::Z][axis].scale(sign * 0.4);
                    }
                    let b = h.create_body(&body)?;
                    let mut def = SixDofJointDef::default();
                    def.motor_state[3 + axis] = state;
                    def.motor_settings[3 + axis] = MotorSettings::new(2.0, 1.0);
                    def.motor_settings[3 + axis].set_torque_limits(-0.2, 0.5);
                    def.max_friction[3 + axis] = 0.2;
                    let angles = [Vec3::X, Vec3::Y, Vec3::Z][axis].scale(sign * 0.6);
                    def.target_orientation = part::euler_xyz_to_quat(angles, MATH);
                    def.target_angular_velocity = if state == MotorState::Velocity {
                        angles
                    } else {
                        Vec3::ZERO
                    };
                    let j = if swing_twist_joint {
                        h.create_swing_twist_joint(
                            a,
                            b,
                            &SwingTwistJointDef {
                                plane_half_cone_angle: PI,
                                normal_half_cone_angle: PI,
                                twist_min_angle: -PI,
                                twist_max_angle: PI,
                                twist_motor_state: if axis == 0 { state } else { MotorState::Off },
                                swing_motor_state: if axis > 0 { state } else { MotorState::Off },
                                twist_motor_settings: def.motor_settings[3 + axis],
                                swing_motor_settings: def.motor_settings[3 + axis],
                                target_orientation: def.target_orientation,
                                target_angular_velocity: def.target_angular_velocity,
                                max_friction_torque: if state == MotorState::Off { 0.2 } else { 0.0 },
                                ..SwingTwistJointDef::default()
                            },
                        )?
                    } else {
                        h.create_six_dof_joint(a, b, &def)?
                    };
                    let (lo, hi) = if state == MotorState::Off {
                        (-0.2, 0.2)
                    } else {
                        (-0.2, 0.5)
                    };
                    let mut saturated = false;
                    for step in 0..600 {
                        h.step_observed(DT, MATH, |joints, _| {
                            let rows = match &joints.get(j).expect("live joint").kind {
                                JointKind::SixDof(joint) => joint.motor_rot,
                                JointKind::SwingTwist(joint) => [joint.motor_x, joint.motor_y, joint.motor_z],
                                _ => panic!("wrong joint kind"),
                            };
                            for (i, row) in rows.iter().enumerate() {
                                if i == axis {
                                    ff_assert_impulse(row.total_lambda, lo, hi, DT / 4.0);
                                    saturated |= (row.total_lambda - lo * DT / 4.0).abs() < 1.0e-7
                                        || (row.total_lambda - hi * DT / 4.0).abs() < 1.0e-7;
                                } else {
                                    assert_eq!(row.total_lambda, 0.0);
                                }
                            }
                        });
                        if state == MotorState::Off && step == 29 {
                            let speed = h.angular_velocity(b)?.to_array()[axis];
                            assert!((speed - sign * 0.3).abs() < 2.0e-5, "friction ramp {speed}");
                        }
                    }
                    assert!(
                        saturated,
                        "fixture did not reach a cap: {state:?}, {axis}, {sign}"
                    );
                    if state == MotorState::Velocity {
                        assert!((h.angular_velocity(b)?.to_array()[axis] - sign * 0.6).abs() < 1.0e-4);
                    } else if state == MotorState::Off {
                        assert!(h.angular_velocity(b)?.length() < 1.0e-5);
                    } else {
                        let error = part::relative_rotation_error(
                            h.joint_relative_rotation(j)?,
                            def.target_orientation,
                            0b111,
                            MATH,
                        )
                        .length();
                        assert!(
                            error < 1.0e-4,
                            "motor convergence error={error}, swing_twist={swing_twist_joint}, axis={axis}, state={state:?}, sign={sign}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn ff_ellipse_joint_domain_boundary_extremes() {
    let small = DetMath::sin(MATH, 0.5 * DEG);
    for (a, b) in [(small, 0.9), (0.9, small), (0.5, 0.5)] {
        let ellipse = Ellipse::new(a, b);
        for p in [Vec2::new(1.0, 0.0), Vec2::new(0.0, -1.0), Vec2::new(0.6, -0.8)] {
            if ellipse.is_inside(p) {
                continue;
            }
            let q = ellipse.closest_point(p);
            let residual = (q.x / a) * (q.x / a) + (q.y / b) * (q.y / b) - 1.0;
            assert!(residual.abs() < 2.0e-6, "ellipse residual {residual}");
            let reflected = ellipse.closest_point(Vec2::new(-p.x, -p.y));
            assert_eq!(reflected, Vec2::new(-q.x, -q.y));
        }
    }
}

fn ff_substep_relative(joint: &Joint, states: &[crate::solver::BodyState]) -> Quaternion {
    let p = &joint.prep;
    let dq = |index: i32| {
        if index < 0 {
            Quaternion::IDENTITY
        } else {
            states[index as usize].dq
        }
    };
    let a = dq(p.index_a).mul_quat(p.frame_a.q);
    let b = dq(p.index_b).mul_quat(p.frame_b.q);
    a.inv_mul(b)
}

#[test]
fn ff_angular_endpoint_ties_and_negative_representatives() {
    for swing_type in [SwingType::Cone, SwingType::Pyramid] {
        let mut limits = part::SwingTwistPart::default();
        limits.swing_type = swing_type;
        limits.set_limits((-PI / 2.0, PI / 2.0), (-PI, PI), (-PI, PI), MATH);
        for sign in [1.0, -1.0] {
            let twist = Quaternion::new(Vec3::new(sign, 0.0, 0.0), 0.0);
            let (_, clamped, _) = limits.clamp_swing_twist(Quaternion::IDENTITY, twist, MATH);
            assert!(
                (part::twist_angle_x(clamped, MATH) + PI / 2.0).abs() < 1.0e-6,
                "lower endpoint wins a tie: {clamped:?}"
            );
        }
    }
}

#[test]
fn ff_linear_passive_friction_caps_each_axis_and_ramps() -> R {
    for axis in 0..3 {
        for sign in [1.0, -1.0] {
            let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
            let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
            let b = h.create_body(&HarnessBodyDef {
                linear_velocity: [Vec3::X, Vec3::Y, Vec3::Z][axis].scale(sign * 0.4),
                ..small_box(Vec3::ZERO)
            })?;
            let mut def = SixDofJointDef::default();
            def.max_friction[axis] = 0.2;
            let j = h.create_six_dof_joint(a, b, &def)?;
            for step in 0..180 {
                h.step_observed(DT, MATH, |joints, _| {
                    let JointKind::SixDof(joint) = &joints.get(j).expect("live joint").kind else {
                        panic!("wrong joint kind")
                    };
                    for row in joint.motor_trans {
                        ff_assert_impulse(row.total_lambda, -0.2, 0.2, DT / 4.0);
                    }
                });
                if step == 29 {
                    let speed = h.linear_velocity(b)?.to_array()[axis];
                    assert!(
                        (speed - sign * 0.3).abs() < 2.0e-5,
                        "linear friction ramp {speed}"
                    );
                }
            }
            assert!(h.linear_velocity(b)?.length() < 1.0e-5);
        }
    }
    Ok(())
}

#[test]
fn ff_two_axis_motor_projection_removes_inactive_twist() {
    let mixed = part::euler_xyz_to_quat(Vec3::new(0.8, -0.6, 0.4), MATH);
    let (swing, _) = swing_twist_x(mixed);
    let projected = part::relative_rotation_error(Quaternion::IDENTITY, mixed, 0b110, MATH);
    let expected = part::relative_rotation_error(Quaternion::IDENTITY, swing, 0b111, MATH);
    assert!((projected - expected).length() < 1.0e-6);
    assert!(projected.x.abs() < 1.0e-6);
    let full = part::relative_rotation_error(Quaternion::IDENTITY, mixed, 0b111, MATH);
    assert!((projected - full).length() > 0.5);
}

#[test]
fn ff_saturated_position_motor_matches_scalar_implicit_spring() -> R {
    let mut h = JointHarness::new(Vec3::ZERO, 4, Mode::Strict);
    let a = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
    let b = h.create_body(&HarnessBodyDef {
        inertia: crate::linalg::Mat3::IDENTITY,
        ..small_box(Vec3::ZERO)
    })?;
    let mut def = SixDofJointDef::default();
    def.motor_state[3] = MotorState::Position;
    def.motor_settings[3] = MotorSettings::new(2.0, 1.0);
    def.motor_settings[3].set_torque_limits(-0.2, 0.5);
    def.target_orientation = part::euler_xyz_to_quat(Vec3::new(0.6, 0.0, 0.0), MATH);
    let j = h.create_six_dof_joint(a, b, &def)?;
    let dt = DT / 4.0;
    let omega = 4.0 * PI;
    let stiffness = omega * omega;
    let damping = 2.0 * omega;
    let mut angle = 0.0;
    let mut velocity = 0.0;
    for step in 0..600 {
        for _ in 0..4 {
            let next =
                (velocity - dt * stiffness * (angle - 0.6)) / (1.0 + dt * damping + dt * dt * stiffness);
            let torque = det_clamp((next - velocity) / dt, -0.2, 0.5);
            velocity += dt * torque;
            angle += 2.0 * DetMath::atan2(MATH, 0.5 * dt * velocity, 1.0);
        }
        h.step(DT, MATH);
        let (_, _, actual) = h.joint_swing_twist_x(j, MATH)?;
        assert!(
            (actual - angle).abs() < 2.0e-4,
            "step {step}: angle {actual} != scalar {angle}"
        );
        assert!((h.angular_velocity(b)?.x - velocity).abs() < 2.0e-4);
    }
    println!("saturated 2 Hz unit-inertia scalar: angle={angle}, velocity={velocity}");
    assert!(
        (angle - 0.6).abs() > 0.1,
        "this torque-limited reference is still settling at ten seconds"
    );
    Ok(())
}

#[test]
fn ff_motor_empty_mask_has_no_rotation_error() {
    let current = part::euler_xyz_to_quat(Vec3::new(0.4, -0.2, 0.7), MATH);
    let target = part::euler_xyz_to_quat(Vec3::new(-0.8, 0.6, -0.3), MATH);
    for mask in [0, 0b1000, 0b1111_1000] {
        assert_eq!(
            part::relative_rotation_error(current, target, mask, MATH),
            Vec3::ZERO
        );
    }
    for mask in 1..=0b111 {
        assert_eq!(
            part::relative_rotation_error(current, target, mask | 0b1111_1000, MATH),
            part::relative_rotation_error(current, target, mask, MATH)
        );
    }
}

/// Coupled `SixDofJoint` rotational position motors with locked anchors settle cleanly without
/// ringing, preserve `Mode::Fast == Mode::Strict` parity every step, and round-trip bit-for-bit
/// across a mid-run `DetState` snapshot despite caching substep motor errors for the relax pass.
#[test]
fn coupled_six_dof_position_motor_chain_settles_and_round_trips() -> R {
    let build = |mode: Mode| -> Result<(JointHarness, [HarnessBodyId; 2], [JointId; 2]), JointError> {
        let mut h = JointHarness::new(Vec3::new(0.0, -9.81, 0.0), 4, mode);
        let anchor = h.create_body(&HarnessBodyDef::fixed(Vec3::ZERO))?;
        let link1 = h.create_body(&HarnessBodyDef {
            angular_velocity: Vec3::new(0.3, 0.5, -0.2),
            ..HarnessBodyDef::solid_box(Vec3::new(0.0, 0.25, 0.0), Vec3::new(0.06, 0.25, 0.06), 4.0)
        })?;
        let link2 = h.create_body(&HarnessBodyDef {
            angular_velocity: Vec3::new(-0.2, -0.4, 0.3),
            ..HarnessBodyDef::solid_box(Vec3::new(0.0, 0.75, 0.0), Vec3::new(0.06, 0.25, 0.06), 3.0)
        })?;

        let drive = |a_off: Vec3, b_off: Vec3| {
            let mut def = SixDofJointDef {
                base: base(a_off, b_off),
                swing_type: SwingType::Pyramid,
                ..SixDofJointDef::default()
            };
            for axis in [
                SixDofAxis::TranslationX,
                SixDofAxis::TranslationY,
                SixDofAxis::TranslationZ,
            ] {
                def.make_fixed_axis(axis);
            }
            let settings =
                MotorSettings::with_limits(SpringSettings::stiffness_and_damping(800.0, 40.0), 0.0, 600.0);
            for axis in [
                SixDofAxis::RotationX,
                SixDofAxis::RotationY,
                SixDofAxis::RotationZ,
            ] {
                def.make_free_axis(axis);
                let i = axis.index();
                def.motor_state[i] = MotorState::Position;
                def.motor_settings[i] = settings;
            }
            def
        };

        let j1 = h.create_six_dof_joint(anchor, link1, &drive(Vec3::ZERO, Vec3::new(0.0, -0.25, 0.0)))?;
        let j2 = h.create_six_dof_joint(
            link1,
            link2,
            &drive(Vec3::new(0.0, 0.25, 0.0), Vec3::new(0.0, -0.25, 0.0)),
        )?;
        Ok((h, [link1, link2], [j1, j2]))
    };

    let (mut strict, [link1, link2], [j1, j2]) = build(Mode::Strict)?;
    let (mut fast, _, _) = build(Mode::Fast)?;
    let mut saved: Option<(Vec<u8>, u64)> = None;

    for step in 0..300 {
        strict.step(DT, MATH);
        fast.step(DT, MATH);
        let s = strict.state_hash();
        assert_eq!(s, fast.state_hash(), "Fast diverged from Strict at step {step}");
        if step == 119 {
            saved = Some((to_bytes(&strict).expect("save snapshot"), s));
        }
    }

    let final_hash = strict.state_hash();
    let (bytes, mid_hash) = saved.expect("saved at step 119");
    let mut restored: JointHarness = from_bytes(&bytes, DetReadLimits::DEFAULT).expect("load snapshot");
    assert_eq!(restored.state_hash(), mid_hash, "restored mid-run hash mismatch");
    step_n(&mut restored, 180);
    assert_eq!(restored.state_hash(), final_hash, "restored end hash mismatch");

    let w1 = strict.angular_velocity(link1)?;
    let w2 = strict.angular_velocity(link2)?;
    assert!(
        w1.length() < 0.02 && w2.length() < 0.02,
        "coupled position motors did not settle: w1={w1:?}, w2={w2:?}"
    );
    let err1 = part::relative_rotation_error(
        strict.joint_relative_rotation(j1)?,
        Quaternion::IDENTITY,
        0b111,
        MATH,
    );
    let err2 = part::relative_rotation_error(
        strict.joint_relative_rotation(j2)?,
        Quaternion::IDENTITY,
        0b111,
        MATH,
    );
    assert!(
        err1.length() < 0.03 && err2.length() < 0.03,
        "coupled position motors drifted: err1={err1:?}, err2={err2:?}"
    );
    Ok(())
}
