// SPDX-License-Identifier: MPL-2.0
//! Spec 64 § 9 test 15: a clamped B-spline of degree 1 to 5 passes exactly through its first and last
//! control points at the domain ends (the last-span edge case), on uniform and non-uniform knot
//! vectors with repeated inner knots, and agrees with an independent Cox–de Boor evaluation inside.

use regia_core::math::Vec3;
use regia_scene::bspline::{BSPLINE_MAX_DEGREE, ClampedBSpline};

/// A small deterministic generator (64-bit LCG, top bits) so the test needs no RNG crate.
struct Lcg(u64);

impl Lcg {
    fn next_f64(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn control_points(rng: &mut Lcg, n: usize) -> Vec<Vec3> {
    (0..n)
        .map(|_| {
            Vec3::new(
                (rng.next_f64() * 200.0 - 100.0) as f32,
                (rng.next_f64() * 20.0 - 10.0) as f32,
                (rng.next_f64() * 2000.0 - 1000.0) as f32,
            )
        })
        .collect()
}

/// A clamped knot vector over `[start, end]` with random inner knots, some repeated up to `degree`
/// times.
fn random_knots(rng: &mut Lcg, degree: usize, points: usize, start: f64, end: f64) -> Vec<f64> {
    let inner = points - degree - 1;
    let mut values: Vec<f64> = Vec::with_capacity(inner);
    while values.len() < inner {
        let v = start + (end - start) * (0.05 + 0.9 * rng.next_f64());
        let repeat = 1 + (rng.next_f64() * degree as f64) as usize;
        for _ in 0..repeat.min(inner - values.len()) {
            values.push(v);
        }
    }
    values.sort_by(f64::total_cmp);
    std::iter::repeat_n(start, degree + 1)
        .chain(values)
        .chain(std::iter::repeat_n(end, degree + 1))
        .collect()
}

/// The Cox–de Boor basis recursion with half-open intervals, closing the last non-empty interval at
/// the domain end: an independent reference for interior points.
fn basis(knots: &[f64], i: usize, p: usize, u: f64, end: f64) -> f64 {
    if p == 0 {
        let (a, b) = (knots[i], knots[i + 1]);
        let last = b == end && a < b;
        return if (a <= u && u < b) || (last && u == end) {
            1.0
        } else {
            0.0
        };
    }
    let mut value = 0.0;
    let d1 = knots[i + p] - knots[i];
    if d1 > 0.0 {
        value += (u - knots[i]) / d1 * basis(knots, i, p - 1, u, end);
    }
    let d2 = knots[i + p + 1] - knots[i + 1];
    if d2 > 0.0 {
        value += (knots[i + p + 1] - u) / d2 * basis(knots, i + 1, p - 1, u, end);
    }
    value
}

fn reference(knots: &[f64], degree: usize, points: &[Vec3], u: f64) -> [f64; 3] {
    let end = knots[points.len()];
    let mut sum = [0.0; 3];
    for (i, q) in points.iter().enumerate() {
        let w = basis(knots, i, degree, u, end);
        sum[0] += w * f64::from(q.x);
        sum[1] += w * f64::from(q.y);
        sum[2] += w * f64::from(q.z);
    }
    sum
}

#[test]
fn every_degree_passes_through_its_end_control_points() {
    let mut rng = Lcg(0x5eed_b5b1);
    let mut checked = 0;
    for degree in 1..=BSPLINE_MAX_DEGREE {
        for extra in 0..8 {
            let count = degree + 1 + extra;
            let points = control_points(&mut rng, count);
            let (first, last) = (points[0], points[count - 1]);
            let uniform = ClampedBSpline::uniform(degree, &points).expect("uniform");
            assert_eq!(uniform.at(0.0), first, "degree {degree}, {count} points: start");
            assert_eq!(uniform.at(1.0), last, "degree {degree}, {count} points: end");
            for (start, end) in [(0.0, 1.0), (-3.5, 12.25), (1000.0, 1000.001), (0.1, 0.3)] {
                let knots = random_knots(&mut rng, degree, count, start, end);
                let curve = ClampedBSpline::new(degree, knots.clone(), &points)
                    .unwrap_or_else(|e| panic!("degree {degree} {knots:?}: {e}"));
                assert_eq!(curve.domain(), (start, end));
                assert_eq!(curve.at(start), first, "degree {degree} {knots:?}: start");
                assert_eq!(curve.at(end), last, "degree {degree} {knots:?}: end");
                // The span at the end is the last non-empty one, never an empty span past it.
                assert_eq!(curve.span(end), count - 1, "{knots:?}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 5 * 8 * 4);
}

#[test]
fn the_interior_matches_the_basis_recursion() {
    let mut rng = Lcg(0x0b5b_1e55);
    for degree in 1..=BSPLINE_MAX_DEGREE {
        for extra in [0, 1, 3, 6] {
            let count = degree + 1 + extra;
            let points = control_points(&mut rng, count);
            let knots = random_knots(&mut rng, degree, count, -2.0, 5.0);
            let curve = ClampedBSpline::new(degree, knots.clone(), &points).expect("curve");
            // Every inner knot (where a half-open search changes span) plus random parameters.
            let mut params: Vec<f64> = knots.clone();
            params.extend((0..40).map(|_| -2.0 + 7.0 * rng.next_f64()));
            for u in params {
                let got = curve.at(u);
                let want = reference(&knots, degree, &points, u);
                let err = (f64::from(got.x) - want[0])
                    .abs()
                    .max((f64::from(got.y) - want[1]).abs())
                    .max((f64::from(got.z) - want[2]).abs());
                // Control points reach 1000; f32 output rounds at about 6e-5 there.
                assert!(err < 2.0e-4, "degree {degree} u {u} {knots:?}: {got} vs {want:?}");
            }
        }
    }
}

#[test]
fn the_reference_recursion_needs_the_closed_last_interval() {
    // Without the last-interval rule every basis function is zero at the domain end and the curve
    // collapses to the origin there: the edge case the evaluator's span rule handles.
    let knots = [0.0, 0.0, 0.0, 0.5, 1.0, 1.0, 1.0];
    let open_end = |i: usize| {
        fn open(knots: &[f64], i: usize, p: usize, u: f64) -> f64 {
            if p == 0 {
                return if knots[i] <= u && u < knots[i + 1] {
                    1.0
                } else {
                    0.0
                };
            }
            let mut v = 0.0;
            if knots[i + p] > knots[i] {
                v += (u - knots[i]) / (knots[i + p] - knots[i]) * open(knots, i, p - 1, u);
            }
            if knots[i + p + 1] > knots[i + 1] {
                v +=
                    (knots[i + p + 1] - u) / (knots[i + p + 1] - knots[i + 1]) * open(knots, i + 1, p - 1, u);
            }
            v
        }
        open(&knots, i, 2, 1.0)
    };
    assert!((0..4).all(|i| open_end(i) == 0.0));
    assert_eq!(basis(&knots, 3, 2, 1.0, 1.0), 1.0);
}
