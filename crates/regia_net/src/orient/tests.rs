// SPDX-License-Identifier: MPL-2.0
//! Edge cases of the shared rotation and angle blends.

use core::f32::consts::{FRAC_PI_2, PI, TAU};

use glam::{Quat, Vec3};

use super::*;

fn unit(q: Quat) -> bool {
    (q.length() - 1.0).abs() < 1e-6
}

/// The rotation angle between two rotations, sign-blind (`q` and `-q` are one rotation).
/// `atan2` of the relative rotation's vector and scalar parts in f64: an f32 `acos` of the dot
/// cannot resolve angles below about 7e-4 rad, which is coarser than the bounds checked here.
fn angle(a: Quat, b: Quat) -> f32 {
    let d = a.conjugate() * b;
    let (x, y, z, w) = (f64::from(d.x), f64::from(d.y), f64::from(d.z), f64::from(d.w));
    (2.0 * (x * x + y * y + z * z).sqrt().atan2(w.abs())) as f32
}

#[test]
fn endpoints_are_the_inputs() {
    let a = Quat::from_rotation_y(0.3);
    let b = Quat::from_rotation_x(1.1);
    assert!(angle(blend_rotation(a, b, 0.0), a) < 1e-6);
    assert!(angle(blend_rotation(a, b, 1.0), b) < 1e-6);
}

#[test]
fn the_short_arc_is_taken_across_hemispheres() {
    // 170° and -170° of yaw are 20° apart; the second sits in the other hemisphere.
    let a = Quat::from_rotation_y(170f32.to_radians());
    let b = Quat::from_rotation_y(-170f32.to_radians());
    let m = blend_rotation(a, b, 0.5);
    assert!(unit(m));
    assert!(angle(m, Quat::from_rotation_y(PI)) < 1e-4, "{m:?}");
    // The same pair with `b` negated (what a smallest-three decode may hand back) blends the same.
    let n = blend_rotation(a, -b, 0.5);
    assert!(angle(m, n) < 1e-6);
}

#[test]
fn antipodal_inputs_are_one_rotation() {
    let a = Quat::from_axis_angle(Vec3::new(1.0, 2.0, 3.0).normalize(), 0.7);
    for t in [0.0, 0.25, 0.5, 0.75, 1.0] {
        let m = blend_rotation(a, -a, t);
        assert!(unit(m), "{m:?}");
        assert!(angle(m, a) < 1e-5, "t {t}: {m:?}");
    }
}

#[test]
fn half_a_turn_apart_stays_unit_and_on_the_axis() {
    // A 180° rotation between samples: the quaternion dot is 0 up to rounding, so either way
    // round is a shortest arc (which one depends on the sign of that rounding). The blend must
    // stay unit, on the yaw great circle, and a quarter turn from both ends.
    let a = Quat::IDENTITY;
    let b = Quat::from_rotation_y(PI);
    let m = blend_rotation(a, b, 0.5);
    assert!(unit(m));
    let off = angle(m, Quat::from_rotation_y(FRAC_PI_2)).min(angle(m, Quat::from_rotation_y(-FRAC_PI_2)));
    assert!(off < 1e-5, "{m:?}");
    assert!((angle(m, a) - FRAC_PI_2).abs() < 1e-5, "{m:?}");
    assert!((angle(m, b) - FRAC_PI_2).abs() < 1e-5, "{m:?}");
}

#[test]
fn a_tiny_angle_blends_without_loss() {
    let a = Quat::from_rotation_y(1.0);
    let b = Quat::from_rotation_y(1.0 + 1e-5);
    let m = blend_rotation(a, b, 0.5);
    assert!(unit(m));
    assert!(angle(m, a) <= 1e-5 + 1e-6);
    // Identical inputs return that rotation for any t.
    for t in [0.0, 0.3, 1.0] {
        assert!(angle(blend_rotation(a, a, t), a) < 1e-6);
    }
}

#[test]
fn near_unit_inputs_come_out_unit() {
    // Decoded smallest-three values are within a quantization step of unit length.
    let a = Quat::from_rotation_y(0.4) * 1.003;
    let b = Quat::from_rotation_y(0.9) * 0.996;
    let m = blend_rotation(a, b, 0.5);
    assert!(unit(m), "{m:?}");
    assert!(angle(m, Quat::from_rotation_y(0.65)) < 2e-3, "{m:?}");
}

#[test]
fn a_bad_input_falls_back_to_the_other_or_the_identity() {
    let a = Quat::from_rotation_y(0.5);
    let zero = Quat::from_xyzw(0.0, 0.0, 0.0, 0.0);
    let nan = Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0);
    assert!(angle(blend_rotation(a, zero, 0.5), a) < 1e-6);
    assert!(angle(blend_rotation(nan, a, 0.5), a) < 1e-6);
    assert_eq!(blend_rotation(zero, nan, 0.5), Quat::IDENTITY);
    // Unnormalized but usable input is normalized, not passed through.
    let big = Quat::from_rotation_x(0.2) * 5.0;
    assert!(unit(blend_rotation(big, zero, 0.2)));
}

#[test]
fn a_constant_yaw_sweep_has_no_flip_or_drift() {
    // Two full turns in 7.5° steps, blended at quarter steps: each blend stays between its two
    // samples, so the shown yaw never jumps and returns exactly to each sample.
    let step = 7.5f32.to_radians();
    for i in 0..96 {
        let a = Quat::from_rotation_y(step * i as f32);
        let b = Quat::from_rotation_y(step * (i + 1) as f32);
        for k in 0..=4 {
            let t = k as f32 / 4.0;
            let m = blend_rotation(a, b, t);
            assert!(unit(m));
            let want = Quat::from_rotation_y(step * (i as f32 + t));
            // Normalized lerp versus constant rate at 7.5°: well under 0.01°.
            assert!(angle(m, want) < 2e-4, "step {i} t {t}: {}", angle(m, want));
        }
    }
}

#[test]
fn the_shared_core_matches_the_legacy_blend_bit_for_bit() {
    // The ECS interpolator and lag-compensation ring blended `a * (1 - t) + b' * t` with glam
    // arithmetic and a scalar normalization; the shared core must keep those bits.
    let pairs = [
        (Quat::from_rotation_y(0.1), -Quat::from_rotation_y(0.3)),
        (
            Quat::from_xyzw(0.123_456_7, -0.654_321, 0.333_333_3, 0.666_666_7),
            Quat::from_rotation_z(2.0),
        ),
        (Quat::from_rotation_x(3.0), Quat::from_rotation_x(-3.0)),
    ];
    for (a, b) in pairs {
        for t in [0.0, 0.125, 0.5, 0.875, 1.0] {
            let flip = if a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w < 0.0 {
                -b
            } else {
                b
            };
            let q = a * (1.0 - t) + flip * t;
            let legacy = crate::scalar::normalize4(q.to_array()).map_or(q, Quat::from_array);
            let shared = short_arc(a, b, t).unwrap_or_else(|| short_arc_raw(a, b, t));
            assert_eq!(
                legacy.to_array().map(f32::to_bits),
                shared.to_array().map(f32::to_bits)
            );
        }
    }
}

#[test]
fn angles_blend_the_short_way_across_the_seam() {
    let a = 179f32.to_radians();
    let b = -179f32.to_radians();
    let m = blend_angle(a, b, 0.5);
    assert!((m.abs() - PI).abs() < 1e-5, "{m}");
    let q = blend_angle(a, b, 0.25);
    assert!((q - 179.5f32.to_radians()).abs() < 1e-5, "{q}");
    let r = blend_angle(a, b, 0.75);
    assert!((r + 179.5f32.to_radians()).abs() < 1e-5, "{r}");
    // Away from the seam it is the linear blend.
    assert!((blend_angle(0.2, 0.6, 0.5) - 0.4).abs() < 1e-6);
}

#[test]
fn angle_edge_cases() {
    // Half a turn apart blends in the positive direction from either sign.
    assert!((blend_angle(0.0, PI, 0.5) - FRAC_PI_2).abs() < 1e-6);
    assert!((blend_angle(0.0, -PI, 0.5) - FRAC_PI_2).abs() < 1e-6);
    // Unwrapped inputs (several turns) land in [-π, π).
    let m = blend_angle(3.0 * TAU + 0.1, -5.0 * TAU + 0.3, 0.5);
    assert!((m - 0.2).abs() < 1e-4, "{m}");
    for x in [-10.0, -PI, -1.0, 0.0, 1.0, PI, 10.0, 1e4] {
        let w = wrap_angle(x);
        assert!((-PI..PI).contains(&w), "{x} -> {w}");
    }
    assert_eq!(blend_angle(0.5, f32::NAN, 0.5), 0.5);
    assert_eq!(blend_angle(f32::INFINITY, 0.5, 0.5), 0.5);
}
