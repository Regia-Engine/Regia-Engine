// SPDX-License-Identifier: MPL-2.0
//! Clamped B-spline curves of degree 1 to [`BSPLINE_MAX_DEGREE`] (`docs/specs/64-splines-polygons-roads.md`
//! § 2.5), the curve form CAD and DCC files store (NURBS curves with unit weights).
//!
//! A [`ClampedBSpline`] holds `n + 1` control points, a degree `p` and `n + p + 2` non-decreasing
//! knots whose first `p + 1` and last `p + 1` values are equal (a *clamped*, or open-uniform, knot
//! vector). Such a curve starts exactly at the first control point and ends exactly at the last one.
//!
//! Evaluation is de Boor's algorithm (de Boor 1972, *On calculating with B-splines*), in `f64`:
//! - the knot span holding `u` is the largest `k` in `p..=n` with `knots[k] <= u`. At the domain end
//!   `u = knots[n + 1]` no half-open span `[knots[k], knots[k + 1])` holds `u`, so the end belongs to the
//!   last non-empty span `n` (the usual edge case: a half-open search finds nothing there, or picks an
//!   empty span past it, and the curve drops to zero or divides by zero at its own end);
//! - each blend is `(1 - a) * left + a * right`, so a weight of exactly 0 or 1 returns the point it
//!   selects exactly (a `-0.0` coordinate may come back as `0.0`). At either end of a clamped curve
//!   every weight is exactly 0 (start) or 1 (end), which is why [`ClampedBSpline::at`] returns the
//!   first and last control points exactly.
//!
//! Pure and deterministic: no transcendental functions, no clocks, no randomness; the same curve and
//! parameter give the same bits on every platform. Provenance: `docs/provenance.md` ("Clamped
//! B-spline evaluation").

use regia_core::math::Vec3;

/// The highest degree a [`ClampedBSpline`] accepts (quintic).
pub const BSPLINE_MAX_DEGREE: usize = 5;

/// The most control points a [`ClampedBSpline`] accepts (the same bound as a `Spline`).
pub const BSPLINE_MAX_POINTS: usize = crate::spline::SPLINE_MAX_POINTS;

/// Why a [`ClampedBSpline`] could not be built. Each variant has a stable [`code`](BSplineError::code).
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum BSplineError {
    /// The degree is 0 or above [`BSPLINE_MAX_DEGREE`].
    #[error("degree {0} is outside 1..={BSPLINE_MAX_DEGREE}")]
    Degree(usize),
    /// Fewer than `degree + 1` control points, or more than [`BSPLINE_MAX_POINTS`].
    #[error("{points} control points: a degree-{degree} curve needs {} to {BSPLINE_MAX_POINTS}", degree + 1)]
    PointCount {
        /// Control points given.
        points: usize,
        /// The curve's degree.
        degree: usize,
    },
    /// The knot vector does not have `points + degree + 1` values.
    #[error("{got} knots: {points} control points of degree {degree} need {}", points + degree + 1)]
    KnotCount {
        /// Knots given.
        got: usize,
        /// Control points given.
        points: usize,
        /// The curve's degree.
        degree: usize,
    },
    /// A knot or a control point is NaN or infinite.
    #[error("knots and control points must be finite")]
    NonFinite,
    /// A knot is smaller than the one before it.
    #[error("knot {0} is smaller than the knot before it")]
    Decreasing(usize),
    /// The first or last `degree + 1` knots are not equal, or a run of equal knots at an end is
    /// longer than that (the curve would not start or end at its end control points).
    #[error("the knot vector is not clamped: each end needs exactly degree + 1 equal knots")]
    NotClamped,
}

impl BSplineError {
    /// The stable lowercase code of this error (agent `data.reason`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Degree(_) => "bspline_degree",
            Self::PointCount { .. } => "bspline_point_count",
            Self::KnotCount { .. } => "bspline_knot_count",
            Self::NonFinite => "bspline_non_finite",
            Self::Decreasing(_) => "bspline_knots_decreasing",
            Self::NotClamped => "bspline_not_clamped",
        }
    }
}

/// A clamped B-spline curve: control points, degree and a clamped knot vector (module docs).
#[derive(Clone, Debug, PartialEq)]
pub struct ClampedBSpline {
    degree: usize,
    knots: Vec<f64>,
    points: Vec<[f64; 3]>,
}

impl ClampedBSpline {
    /// A curve from explicit knots; checks every rule in [`BSplineError`].
    ///
    /// # Errors
    /// The first rule the input breaks, in the order degree, point count, knot count, finiteness,
    /// order, clamping.
    pub fn new(degree: usize, knots: Vec<f64>, points: &[Vec3]) -> Result<Self, BSplineError> {
        if degree == 0 || degree > BSPLINE_MAX_DEGREE {
            return Err(BSplineError::Degree(degree));
        }
        if points.len() <= degree || points.len() > BSPLINE_MAX_POINTS {
            return Err(BSplineError::PointCount {
                points: points.len(),
                degree,
            });
        }
        if knots.len() != points.len() + degree + 1 {
            return Err(BSplineError::KnotCount {
                got: knots.len(),
                points: points.len(),
                degree,
            });
        }
        if !knots.iter().all(|k| k.is_finite()) || !points.iter().all(|p| p.is_finite()) {
            return Err(BSplineError::NonFinite);
        }
        if let Some(i) = knots.windows(2).position(|w| w[1] < w[0]) {
            return Err(BSplineError::Decreasing(i + 1));
        }
        let n = points.len() - 1;
        let (start, end) = (knots[degree], knots[n + 1]);
        // Exactly degree + 1 equal knots at each end: the run must not reach into the domain.
        let clamped = knots[..=degree].iter().all(|&k| k == start)
            && knots[n + 1..].iter().all(|&k| k == end)
            && knots[degree + 1] > start
            && knots[n] < end;
        if !clamped {
            return Err(BSplineError::NotClamped);
        }
        let points = points
            .iter()
            .map(|p| [f64::from(p.x), f64::from(p.y), f64::from(p.z)])
            .collect();
        Ok(Self {
            degree,
            knots,
            points,
        })
    }

    /// A curve through `points` on the clamped uniform knot vector over `[0, 1]`: `degree + 1`
    /// zeros, the inner knots `1/m, 2/m, …` with `m = points - degree`, then `degree + 1` ones.
    ///
    /// # Errors
    /// As [`ClampedBSpline::new`] (degree, point count, finiteness).
    pub fn uniform(degree: usize, points: &[Vec3]) -> Result<Self, BSplineError> {
        if degree == 0 || degree > BSPLINE_MAX_DEGREE {
            return Err(BSplineError::Degree(degree));
        }
        if points.len() <= degree || points.len() > BSPLINE_MAX_POINTS {
            return Err(BSplineError::PointCount {
                points: points.len(),
                degree,
            });
        }
        let spans = points.len() - degree;
        let knots = std::iter::repeat_n(0.0, degree + 1)
            .chain((1..spans).map(|i| i as f64 / spans as f64))
            .chain(std::iter::repeat_n(1.0, degree + 1))
            .collect();
        Self::new(degree, knots, points)
    }

    /// The degree `p`.
    #[must_use]
    pub fn degree(&self) -> usize {
        self.degree
    }

    /// The knot vector (`points + degree + 1` values).
    #[must_use]
    pub fn knots(&self) -> &[f64] {
        &self.knots
    }

    /// The number of control points.
    #[must_use]
    pub fn point_count(&self) -> usize {
        self.points.len()
    }

    /// The parameter domain `[knots[p], knots[n + 1]]`.
    #[must_use]
    pub fn domain(&self) -> (f64, f64) {
        (self.knots[self.degree], self.knots[self.points.len()])
    }

    /// The knot span holding `u` (already inside the domain): the largest `k` in `p..=n` with
    /// `knots[k] <= u`, so the domain end falls in the last non-empty span `n`.
    #[must_use]
    pub fn span(&self, u: f64) -> usize {
        let (p, n) = (self.degree, self.points.len() - 1);
        p + self.knots[p + 1..=n].partition_point(|&k| k <= u)
    }

    /// The point at parameter `u`, clamped to [`domain`](ClampedBSpline::domain); NaN reads as the
    /// start. Exactly the first control point at the domain start and the last at its end.
    #[must_use]
    pub fn at(&self, u: f64) -> Vec3 {
        let (start, end) = self.domain();
        let u = if u.is_nan() { start } else { u.clamp(start, end) };
        let p = self.degree;
        let k = self.span(u);
        let mut d = [[0.0_f64; 3]; BSPLINE_MAX_DEGREE + 1];
        d[..=p].copy_from_slice(&self.points[k - p..=k]);
        for r in 1..=p {
            for j in (r..=p).rev() {
                let i = j + k - p;
                let (lo, hi) = (self.knots[i], self.knots[i + 1 + p - r]);
                let a = (u - lo) / (hi - lo);
                let (left, right) = (d[j - 1], d[j]);
                d[j] = [0, 1, 2].map(|c| (1.0 - a) * left[c] + a * right[c]);
            }
        }
        let [x, y, z] = d[p];
        Vec3::new(x as f32, y as f32, z as f32)
    }

    /// `count` points at evenly spaced parameters over the domain, both ends included (`count` of 1
    /// gives the start).
    #[must_use]
    pub fn sample(&self, count: usize) -> Vec<Vec3> {
        let (start, end) = self.domain();
        match count {
            0 => Vec::new(),
            1 => vec![self.at(start)],
            _ => (0..count)
                .map(|i| {
                    if i == count - 1 {
                        self.at(end)
                    } else {
                        self.at(start + (end - start) * (i as f64 / (count - 1) as f64))
                    }
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(n: usize) -> Vec<Vec3> {
        (0..n)
            .map(|i| {
                let f = i as f32;
                Vec3::new(
                    f * 1.25 - 3.0,
                    ((i * 7) % 5) as f32 * 0.9 + 0.1,
                    2.0 - f * f * 0.3,
                )
            })
            .collect()
    }

    #[test]
    fn error_codes_are_protocol_shaped() {
        let errors = [
            BSplineError::Degree(0),
            BSplineError::PointCount { points: 0, degree: 1 },
            BSplineError::KnotCount {
                got: 0,
                points: 0,
                degree: 1,
            },
            BSplineError::NonFinite,
            BSplineError::Decreasing(1),
            BSplineError::NotClamped,
        ];
        for error in errors {
            let code = error.code();
            assert!(code.starts_with("bspline_"), "{code}");
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
        }
    }

    #[test]
    fn bad_input_is_refused_with_its_code() {
        let p = points(4);
        let code = |r: Result<ClampedBSpline, BSplineError>| r.err().map(|e| e.code());
        assert_eq!(code(ClampedBSpline::uniform(0, &p)), Some("bspline_degree"));
        assert_eq!(
            code(ClampedBSpline::uniform(6, &points(9))),
            Some("bspline_degree")
        );
        assert_eq!(code(ClampedBSpline::uniform(4, &p)), Some("bspline_point_count"));
        assert_eq!(
            code(ClampedBSpline::new(2, vec![0.0; 6], &p)),
            Some("bspline_knot_count")
        );
        let clamped = vec![0.0, 0.0, 0.0, 0.5, 1.0, 1.0, 1.0];
        let mut nan = clamped.clone();
        nan[3] = f64::NAN;
        assert_eq!(code(ClampedBSpline::new(2, nan, &p)), Some("bspline_non_finite"));
        let mut bad_point = p.clone();
        bad_point[1].y = f32::INFINITY;
        assert_eq!(
            code(ClampedBSpline::new(2, clamped.clone(), &bad_point)),
            Some("bspline_non_finite")
        );
        assert_eq!(
            code(ClampedBSpline::new(
                2,
                vec![0.0, 0.0, 0.0, 0.7, 0.5, 1.0, 1.0],
                &p
            )),
            Some("bspline_knots_decreasing")
        );
        for knots in [
            vec![0.0, 0.0, 0.1, 0.5, 1.0, 1.0, 1.0],
            vec![0.0, 0.0, 0.0, 0.5, 0.9, 1.0, 1.0],
            vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
            vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0],
        ] {
            assert_eq!(
                code(ClampedBSpline::new(2, knots.clone(), &p)),
                Some("bspline_not_clamped"),
                "{knots:?}"
            );
        }
        assert!(ClampedBSpline::new(2, clamped, &p).is_ok());
    }

    #[test]
    fn the_domain_end_is_in_the_last_non_empty_span() {
        let curve = ClampedBSpline::uniform(3, &points(7)).expect("curve");
        assert_eq!(curve.span(0.0), 3);
        assert_eq!(curve.span(1.0), 6);
        assert_eq!(curve.span(0.25), 4);
        assert_eq!(curve.span(0.249_999), 3);
    }

    #[test]
    fn a_degree_one_curve_is_the_control_polygon() {
        let p = points(5);
        let curve = ClampedBSpline::uniform(1, &p).expect("curve");
        for (i, q) in p.iter().enumerate() {
            assert_eq!(curve.at(i as f64 / 4.0), *q, "knot {i}");
        }
        let mid = curve.at(0.125);
        assert!((mid - (p[0] + p[1]) * 0.5).length() < 1.0e-6);
    }

    #[test]
    fn sample_counts_and_ends() {
        let p = points(6);
        let curve = ClampedBSpline::uniform(3, &p).expect("curve");
        assert!(curve.sample(0).is_empty());
        assert_eq!(curve.sample(1), vec![p[0]]);
        let s = curve.sample(9);
        assert_eq!((s.len(), s[0], s[8]), (9, p[0], p[5]));
        // Out-of-domain and NaN parameters clamp.
        assert_eq!(
            (curve.at(-3.0), curve.at(7.0), curve.at(f64::NAN)),
            (p[0], p[5], p[0])
        );
    }
}
