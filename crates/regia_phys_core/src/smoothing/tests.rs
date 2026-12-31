// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

fn at(x: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, 0.0, 0.0))
}

fn smoother() -> CorrectionSmoother {
    CorrectionSmoother::new(SmoothingSettings::default()).unwrap()
}

#[test]
fn defaults_are_the_documented_numbers() {
    let s = SmoothingSettings::default();
    assert_eq!(
        (s.snap_distance, s.blend_seconds, s.snap_budget, s.budget_seconds),
        (0.75, 0.150, 30, 60.0)
    );
}

#[test]
fn bad_settings_are_refused() {
    let d = SmoothingSettings::default();
    for s in [
        SmoothingSettings {
            snap_distance: -1.0,
            ..d
        },
        SmoothingSettings {
            blend_seconds: f32::NAN,
            ..d
        },
        SmoothingSettings {
            snap_rotation_dot: 1.5,
            ..d
        },
        SmoothingSettings {
            budget_seconds: 0.0,
            ..d
        },
    ] {
        assert!(CorrectionSmoother::new(s).is_none(), "{s:?}");
    }
}

#[test]
fn small_errors_bleed_off_linearly_over_the_blend_time() {
    let mut s = smoother();
    assert_eq!(s.correct(1, at(0.5), at(0.0)), Correction::Smoothed);
    let mut shown = Vec::new();
    for _ in 0..10 {
        shown.push(s.display(1, at(0.0)).p.x);
        s.advance(0.025);
    }
    assert_eq!(shown[0], 0.5);
    for pair in shown.windows(2) {
        assert!(pair[1] <= pair[0], "{shown:?}");
    }
    // 0.15 s at 0.025 s per frame: half shown after three advances, gone after six (seven with
    // rounding of the f32 countdown).
    assert!((shown[3] - 0.25).abs() < 1e-5, "{shown:?}");
    assert!(shown[6] < 1e-5, "{shown:?}");
    assert_eq!(shown[7], 0.0, "{shown:?}");
    assert_eq!(s.stats().active, 0);
    assert_eq!(s.stats().total_smoothed, 1);
}

#[test]
fn errors_past_the_snap_distance_snap_and_are_counted() {
    let mut s = smoother();
    assert_eq!(s.correct(1, at(0.76), at(0.0)), Correction::Snapped);
    assert_eq!(s.display(1, at(0.0)), at(0.0));
    assert_eq!(s.correct(1, at(0.74), at(0.0)), Correction::Smoothed);
    assert_eq!(s.correct(1, at(0.0), at(0.0)), Correction::None);
    assert_eq!(s.display(1, at(0.0)), at(0.0));
    let st = s.stats();
    assert_eq!(
        (st.total_snaps, st.snaps_in_window, st.over_budget),
        (1, 1, false)
    );
}

#[test]
fn large_rotation_errors_snap() {
    let mut s = smoother();
    // 120 degrees about Y: half angle 60, cos 0.5 < 0.7071.
    let big = Transform::new(Vec3::ZERO, Quaternion::new(Vec3::new(0.0, 0.866_025_4, 0.0), 0.5));
    assert_eq!(s.correct(1, big, Transform::IDENTITY), Correction::Snapped);
    // 60 degrees: half angle 30, cos 0.866 > 0.7071.
    let small = Transform::new(Vec3::ZERO, Quaternion::new(Vec3::new(0.0, 0.5, 0.0), 0.866_025_4));
    assert_eq!(s.correct(1, small, Transform::IDENTITY), Correction::Smoothed);
    let shown = s.display(1, Transform::IDENTITY).q;
    assert!(
        (shown.s - 0.866_025_4).abs() < 1e-5 && (shown.v.y - 0.5).abs() < 1e-5,
        "{shown:?}"
    );
    s.advance(0.15);
    assert_eq!(s.display(1, Transform::IDENTITY), Transform::IDENTITY);
}

#[test]
fn more_than_30_snaps_a_minute_is_over_budget_and_the_window_rolls() {
    let mut s = smoother();
    for i in 0..31 {
        assert_eq!(s.correct(i, at(5.0), at(0.0)), Correction::Snapped);
        s.advance(1.0);
    }
    assert!(s.stats().over_budget, "{:?}", s.stats());
    assert_eq!(s.stats().snaps_in_window, 31);
    // 60 s after the first snap it leaves the window.
    s.advance(29.0);
    assert_eq!(s.stats().snaps_in_window, 30);
    assert!(!s.stats().over_budget);
    s.advance(60.0);
    assert_eq!(s.stats().snaps_in_window, 0);
    assert_eq!(s.stats().total_snaps, 31);
}

#[test]
fn a_new_correction_while_smoothing_starts_from_what_is_shown() {
    let mut s = smoother();
    s.correct(1, at(0.6), at(0.0));
    s.advance(0.075);
    let shown = s.display(1, at(0.0));
    assert!((shown.p.x - 0.3).abs() < 1e-6);
    // The sim moves again to 0.1; the screen must not jump.
    assert_eq!(s.correct(1, shown, at(0.1)), Correction::Smoothed);
    assert!((s.display(1, at(0.1)).p.x - shown.p.x).abs() < 1e-6);
    assert!((s.offset(1).x - 0.2).abs() < 1e-6);
    s.remove(1);
    assert_eq!(s.offset(1), Vec3::ZERO);
}

#[test]
fn zero_blend_time_snaps_without_counting() {
    let mut s = CorrectionSmoother::new(SmoothingSettings {
        blend_seconds: 0.0,
        ..SmoothingSettings::default()
    })
    .unwrap();
    assert_eq!(s.correct(1, at(0.2), at(0.0)), Correction::Smoothed);
    assert_eq!(s.display(1, at(0.0)), at(0.0));
    assert_eq!(s.stats().total_snaps, 0);
}

#[test]
fn bad_frame_times_are_ignored() {
    let mut s = smoother();
    s.correct(1, at(0.5), at(0.0));
    s.advance(f32::NAN);
    s.advance(-1.0);
    assert_eq!(s.display(1, at(0.0)).p.x, 0.5);
    s.clear();
    assert_eq!(s.stats().active, 0);
}

#[test]
fn shorten_takes_length_off_and_keeps_the_pace() {
    let mut s = CorrectionSmoother::new(SmoothingSettings::default()).expect("valid defaults");
    let shown = Transform::from_translation(Vec3::new(0.6, 0.0, 0.0));
    s.correct_with_blend(1, shown, Transform::IDENTITY, 0.6);
    s.advance(0.1);
    assert!((s.offset(1).x - 0.5).abs() < 1e-5);
    s.shorten(1, 0.1);
    assert!((s.offset(1).x - 0.4).abs() < 1e-5);
    s.advance(0.1);
    assert!(
        (s.offset(1).x - 0.3).abs() < 1e-5,
        "still 1 m/s: {:?}",
        s.offset(1)
    );
    for nothing in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        s.shorten(1, nothing);
        assert!((s.offset(1).x - 0.3).abs() < 1e-5);
    }
    s.shorten(2, 0.1);
    assert_eq!(s.offset(2), Vec3::ZERO);
    s.shorten(1, 5.0);
    assert_eq!(s.offset(1), Vec3::ZERO);
}

#[test]
fn shorten_leaves_the_drawn_rotation() {
    let mut s = CorrectionSmoother::new(SmoothingSettings::default()).expect("valid defaults");
    let q = Quaternion::new(Vec3::new(0.0, 0.2, 0.0), 0.98).normalize();
    let shown = Transform {
        p: Vec3::new(0.2, 0.0, 0.0),
        q,
    };
    s.correct(1, shown, Transform::IDENTITY);
    s.advance(0.05);
    let before = s.display(1, Transform::IDENTITY).q;
    s.shorten(1, 1.0);
    let after = s.display(1, Transform::IDENTITY);
    assert!(after.q.dot(before) > 0.999_999, "{before:?} to {:?}", after.q);
    assert_eq!(after.p, Vec3::ZERO);
    s.advance(0.2);
    assert_eq!(s.display(1, Transform::IDENTITY), Transform::IDENTITY);
}
