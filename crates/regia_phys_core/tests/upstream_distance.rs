// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_distance.c, MIT licence.
//! Box3D's distance battery (segment distance, GJK distance, shape cast with and without
//! encroachment, time of impact), with upstream's inputs and tolerances.

use regia_phys_core::narrow::distance::{
    DistanceInput, ShapeCastPairInput, ShapeProxy, SimplexCache, Sweep, ToiInput, ToiState, shape_cast,
    shape_distance, time_of_impact,
};
use regia_phys_core::narrow::vec_math::{FLT_EPSILON, Quaternion, Transform, Vec3, segment_distance};

/// `ENSURE_SMALL(a, tol)`: `|a| <= tol`.
#[track_caller]
fn ensure_small(a: f32, tol: f32) {
    assert!(a.abs() <= tol, "|{a}| > {tol}");
}

/// The unit square in the z = 0 plane (upstream's `vas`).
const SQUARE: [Vec3; 4] = [
    Vec3::new(-1.0, -1.0, 0.0),
    Vec3::new(1.0, -1.0, 0.0),
    Vec3::new(1.0, 1.0, 0.0),
    Vec3::new(-1.0, 1.0, 0.0),
];

/// The segment at x = 2 (upstream's `vbs`).
const SEGMENT_AT_2: [Vec3; 2] = [Vec3::new(2.0, -1.0, 0.0), Vec3::new(2.0, 1.0, 0.0)];

/// A segment 5 mm from the square's +x face.
const SEGMENT_5MM: [Vec3; 2] = [Vec3::new(1.005, -1.0, 0.0), Vec3::new(1.005, 1.0, 0.0)];

#[test]
fn segment_distance_test() {
    let result = segment_distance(
        Vec3::new(-1.0, -1.0, 0.0),
        Vec3::new(-1.0, 1.0, 0.0),
        Vec3::new(2.0, 0.0, 0.0),
        Vec3::new(1.0, 0.0, 0.0),
    );
    ensure_small(result.fraction1 - 0.5, FLT_EPSILON);
    ensure_small(result.fraction2 - 1.0, FLT_EPSILON);
    ensure_small(result.point1.x + 1.0, FLT_EPSILON);
    ensure_small(result.point1.y, FLT_EPSILON);
    ensure_small(result.point1.z, FLT_EPSILON);
    ensure_small(result.point2.x - 1.0, FLT_EPSILON);
    ensure_small(result.point2.y, FLT_EPSILON);
    ensure_small(result.point2.z, FLT_EPSILON);
}

#[test]
fn shape_distance_test() {
    let input = DistanceInput {
        proxy_a: ShapeProxy::new(&SQUARE, 0.0),
        proxy_b: ShapeProxy::new(&SEGMENT_AT_2, 0.0),
        transform: Transform::IDENTITY,
        use_radii: false,
    };
    let mut cache = SimplexCache::default();
    let output = shape_distance(&input, &mut cache, None);
    ensure_small(output.distance - 1.0, FLT_EPSILON);
}

#[test]
fn shape_cast_test() {
    let input = ShapeCastPairInput {
        proxy_a: ShapeProxy::new(&SQUARE, 0.0),
        proxy_b: ShapeProxy::new(&SEGMENT_AT_2, 0.0),
        transform: Transform::IDENTITY,
        translation_b: Vec3::new(-2.0, 0.0, 0.0),
        max_fraction: 1.0,
        can_encroach: false,
    };
    let output = shape_cast(&input);
    assert!(output.hit);
    ensure_small(output.fraction - 0.5, 0.005);
}

/// `EncroachCastInput`: the unit square with a segment resting 2 mm from its +x face, inside the
/// cast target distance but not overlapped.
fn encroach_cast_input(translation_b: Vec3) -> ShapeCastPairInput<'static> {
    static SEGMENT_2MM: [Vec3; 2] = [Vec3::new(1.002, -1.0, 0.0), Vec3::new(1.002, 1.0, 0.0)];
    ShapeCastPairInput {
        proxy_a: ShapeProxy::new(&SQUARE, 0.0),
        proxy_b: ShapeProxy::new(&SEGMENT_2MM, 0.0),
        transform: Transform::IDENTITY,
        translation_b,
        max_fraction: 1.0,
        can_encroach: true,
    }
}

#[test]
fn shape_cast_encroach_recede_test() {
    let output = shape_cast(&encroach_cast_input(Vec3::new(1.0, 0.0, 0.0)));
    assert!(!output.hit);
}

#[test]
fn shape_cast_encroach_slide_test() {
    let output = shape_cast(&encroach_cast_input(Vec3::new(0.0, 2.0, 0.0)));
    assert!(!output.hit);
}

#[test]
fn shape_cast_encroach_closing_test() {
    let output = shape_cast(&encroach_cast_input(Vec3::new(-1.0, 0.0, 0.0)));
    assert!(output.hit);
    ensure_small(output.fraction, FLT_EPSILON);
    ensure_small(output.normal.x - 1.0, 0.001);
}

/// A 5 mm gap: closing consumes the gap down to the retained rest separation.
#[test]
fn shape_cast_encroach_graded_test() {
    let mut input = encroach_cast_input(Vec3::new(-1.0, 0.0, 0.0));
    input.proxy_b = ShapeProxy::new(&SEGMENT_5MM, 0.0);
    let output = shape_cast(&input);
    assert!(output.hit);
    ensure_small(output.fraction - 0.0025, 0.0005);
    ensure_small(output.normal.x - 1.0, 0.001);
}

/// The 5 mm gap closes at fraction 0.0025.
#[test]
fn shape_cast_encroach_max_fraction_test() {
    let mut input = encroach_cast_input(Vec3::new(-1.0, 0.0, 0.0));
    input.proxy_b = ShapeProxy::new(&SEGMENT_5MM, 0.0);
    input.max_fraction = 0.002;
    assert!(!shape_cast(&input).hit);

    input.max_fraction = 0.003;
    let output = shape_cast(&input);
    assert!(output.hit);
    ensure_small(output.fraction - 0.0025, 0.0005);
}

/// A mostly tangential slide with a slight closing component is free.
#[test]
fn shape_cast_encroach_graze_test() {
    let mut input = encroach_cast_input(Vec3::new(-0.001, 2.0, 0.0));
    input.proxy_b = ShapeProxy::new(&SEGMENT_5MM, 0.0);
    assert!(!shape_cast(&input).hit);
}

#[test]
fn shape_cast_start_touching_default_test() {
    let mut input = encroach_cast_input(Vec3::new(1.0, 0.0, 0.0));
    input.can_encroach = false;
    assert!(shape_cast(&input).hit);
}

#[test]
fn shape_cast_encroach_overlap_test() {
    static INSIDE: [Vec3; 2] = [Vec3::new(0.5, -1.0, 0.0), Vec3::new(0.5, 1.0, 0.0)];
    let mut input = encroach_cast_input(Vec3::new(1.0, 0.0, 0.0));
    input.proxy_b = ShapeProxy::new(&INSIDE, 0.0);
    assert!(shape_cast(&input).hit);
}

#[test]
fn time_of_impact_test() {
    let input = ToiInput {
        proxy_a: ShapeProxy::new(&SQUARE, 0.0),
        proxy_b: ShapeProxy::new(&SEGMENT_AT_2, 0.0),
        sweep_a: Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::ZERO,
            c2: Vec3::ZERO,
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        },
        sweep_b: Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::ZERO,
            c2: Vec3::new(-2.0, 0.0, 0.0),
            q1: Quaternion::IDENTITY,
            q2: Quaternion::IDENTITY,
        },
        max_fraction: 1.0,
    };
    let output = time_of_impact(&input);
    assert_eq!(output.state, ToiState::Hit);
    ensure_small(output.fraction - 0.5, 0.005);
}
