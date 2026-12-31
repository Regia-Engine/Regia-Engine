// SPDX-License-Identifier: MPL-2.0
//! Spec 64 § 9 test 15 for the road and curve splines: an open `Spline` evaluated at the parameter
//! ends (by length fraction, by key and by distance) returns its first and last control points
//! exactly, for every tangent mode and for a closed spline's start; the last segment's end is the
//! same edge case as a clamped B-spline's last span.

use regia_core::math::{Affine3A, Vec3};
use regia_scene::spline::{Spline, SplinePoint, TangentMode};

fn points() -> Vec<Vec3> {
    vec![
        Vec3::new(-12.5, 0.25, 3.0),
        Vec3::new(4.0, 1.5, -7.75),
        Vec3::new(19.0, -2.0, 0.5),
        Vec3::new(33.3, 0.0, 11.1),
        Vec3::new(48.0, 3.25, 2.2),
    ]
}

fn spline(mode: TangentMode) -> Spline {
    let mut s = Spline::through(points());
    for p in &mut s.points {
        *p = SplinePoint {
            mode,
            tangent_in: Vec3::new(6.0, 0.0, 2.0),
            tangent_out: Vec3::new(6.0, 0.0, 2.0),
            ..p.clone()
        };
    }
    s
}

#[test]
fn an_open_spline_ends_exactly_on_its_end_points() {
    let p = points();
    let (first, last) = (p[0], p[p.len() - 1]);
    for mode in [
        TangentMode::Auto,
        TangentMode::Linear,
        TangentMode::Free,
        TangentMode::Aligned,
    ] {
        let s = spline(mode);
        s.validate().expect("valid");
        let c = s.curve();
        let n = c.segment_count() as f32;
        assert_eq!(c.at_param(0.0).position, first, "{mode:?} at_param(0)");
        assert_eq!(c.at_param(1.0).position, last, "{mode:?} at_param(1)");
        assert_eq!(c.at_key(0.0).position, first, "{mode:?} at_key(0)");
        assert_eq!(c.at_key(n).position, last, "{mode:?} at_key(n)");
        assert_eq!(c.at_distance(0.0).position, first, "{mode:?} at_distance(0)");
        assert_eq!(
            c.at_distance_f64(c.length_f64()).position,
            last,
            "{mode:?} at_distance(len)"
        );
        assert_eq!(
            c.at_distance(c.length()).position,
            last,
            "{mode:?} at_distance(len f32)"
        );
        // Past the ends clamps to them.
        assert_eq!(c.at_param(2.0).position, last, "{mode:?} past the end");
        assert_eq!(c.at_distance(-1.0).position, first, "{mode:?} before the start");
        let polyline = c.to_polyline(0.01);
        assert_eq!(
            (polyline.first().copied(), polyline.last().copied()),
            (Some(first), Some(last)),
            "{mode:?} polyline ends"
        );
    }
}

#[test]
fn a_world_space_curve_ends_on_the_transformed_end_points() {
    let p = points();
    let transform = Affine3A::from_translation(Vec3::new(1024.0, -8.0, 4096.0));
    let c = spline(TangentMode::Auto).world_curve(&transform);
    let (first, last) = (transform.transform_point3(p[0]), transform.transform_point3(p[4]));
    assert_eq!(c.at_param(0.0).position, first);
    assert_eq!(c.at_param(1.0).position, last);
}

#[test]
fn a_closed_spline_returns_to_its_first_point() {
    let p = points();
    let c = spline(TangentMode::Auto).closed().curve();
    assert_eq!(c.at_param(0.0).position, p[0]);
    assert_eq!(c.at_param(1.0).position, p[0]);
    assert_eq!(c.at_key(c.segment_count() as f32).position, p[0]);
}
