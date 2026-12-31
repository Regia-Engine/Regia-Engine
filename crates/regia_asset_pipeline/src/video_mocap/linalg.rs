// SPDX-License-Identifier: MPL-2.0
//! Small numeric helpers of the lifter: a dense solve, a banded smoother and a shortest path.

/// Solves `a x = b` for a symmetric positive definite `a` (`n` by `n`, row major) by Cholesky
/// factorization. `a` is overwritten; `b` becomes `x`. False when `a` is not positive definite.
pub(crate) fn solve_spd(a: &mut [f64], b: &mut [f64]) -> bool {
    let n = b.len();
    for i in 0..n {
        for j in 0..=i {
            let mut sum = a[i * n + j];
            for k in 0..j {
                sum -= a[i * n + k] * a[j * n + k];
            }
            if i == j {
                if !(sum > 0.0 && sum.is_finite()) {
                    return false;
                }
                a[i * n + i] = sum.sqrt();
            } else {
                a[i * n + j] = sum / a[j * n + j];
            }
        }
    }
    for i in 0..n {
        let mut sum = b[i];
        for k in 0..i {
            sum -= a[i * n + k] * b[k];
        }
        b[i] = sum / a[i * n + i];
    }
    for i in (0..n).rev() {
        let mut sum = b[i];
        for k in i + 1..n {
            sum -= a[k * n + i] * b[k];
        }
        b[i] = sum / a[i * n + i];
    }
    true
}

/// A penalized least-squares smoother over evenly spaced samples: the result minimizes
/// `sum w (y - z)^2 + lambda * sum (difference of z)^2`, with first or second differences. A sample
/// of weight 0 is filled in from its neighbors.
pub(crate) struct Smoother {
    /// The factored normal matrix `L D L^T`: `D`, the first and the second band of `L`.
    d: Vec<f64>,
    l1: Vec<f64>,
    l2: Vec<f64>,
    weights: Vec<f64>,
}

/// Which differences of the result a [`Smoother`] keeps small.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Penalty {
    /// First differences: gaps are filled with straight ramps, ends with constants.
    First,
    /// Second differences: gaps are filled with smooth curves.
    Second,
}

impl Smoother {
    /// Factors the normal matrix for one set of weights.
    pub(crate) fn new(weights: &[f64], lambda: f64, penalty: Penalty) -> Self {
        let n = weights.len();
        // The three bands of `W + lambda * D^T D`; a ridge keeps an all-zero weight list solvable.
        let mut main: Vec<f64> = weights.iter().map(|w| w + 1e-9).collect();
        let mut one = vec![0.0; n];
        let mut two = vec![0.0; n];
        let stencil: &[f64] = match penalty {
            Penalty::First => &[-1.0, 1.0],
            Penalty::Second => &[1.0, -2.0, 1.0],
        };
        for row in 0..(n + 1).saturating_sub(stencil.len()) {
            for (i, a) in stencil.iter().enumerate() {
                for (j, b) in stencil.iter().enumerate().skip(i) {
                    let value = lambda * a * b;
                    match j - i {
                        0 => main[row + i] += value,
                        1 => one[row + i] += value,
                        _ => two[row + i] += value,
                    }
                }
            }
        }
        let (mut d, mut l1, mut l2) = (vec![0.0; n], vec![0.0; n], vec![0.0; n]);
        for i in 0..n {
            let mut pivot = main[i];
            if i >= 1 {
                pivot -= l1[i - 1] * l1[i - 1] * d[i - 1];
            }
            if i >= 2 {
                pivot -= l2[i - 2] * l2[i - 2] * d[i - 2];
            }
            d[i] = pivot.max(1e-12);
            let mut off = one[i];
            if i >= 1 {
                off -= l1[i - 1] * l2[i - 1] * d[i - 1];
            }
            l1[i] = off / d[i];
            l2[i] = two[i] / d[i];
        }
        Self {
            d,
            l1,
            l2,
            weights: weights.to_vec(),
        }
    }

    /// Smooths one channel in place.
    pub(crate) fn apply(&self, y: &mut [f64]) {
        let n = self.d.len().min(y.len());
        for (v, w) in y.iter_mut().zip(&self.weights) {
            *v *= w + 1e-9;
        }
        for i in 0..n {
            if i >= 1 {
                y[i] -= self.l1[i - 1] * y[i - 1];
            }
            if i >= 2 {
                y[i] -= self.l2[i - 2] * y[i - 2];
            }
        }
        for (v, d) in y.iter_mut().zip(&self.d) {
            *v /= d;
        }
        for i in (0..n).rev() {
            if i + 1 < n {
                y[i] -= self.l1[i] * y[i + 1];
            }
            if i + 2 < n {
                y[i] -= self.l2[i] * y[i + 2];
            }
        }
    }
}

/// The `lambda` of a second-difference [`Smoother`] that halves motion at `cutoff` hertz.
pub(crate) fn lambda_for_cutoff(cutoff: f64, rate: f64) -> f64 {
    let half_turn = std::f64::consts::PI * (cutoff / rate).clamp(1e-4, 0.5);
    let gain = 4.0 * half_turn.sin().powi(2);
    1.0 / (gain * gain)
}

/// The cheapest path through layers of choices: `unary[t][i]` is the cost of choice `i` in layer
/// `t`, `step(t, i, j)` the cost of going from choice `i` of layer `t - 1` to choice `j` of layer
/// `t`. Every layer needs at least one choice. Ties go to the lower index.
pub(crate) fn cheapest_path(unary: &[Vec<f64>], step: impl Fn(usize, usize, usize) -> f64) -> Vec<usize> {
    let Some(first) = unary.first() else {
        return Vec::new();
    };
    let mut cost = first.clone();
    let mut back: Vec<Vec<usize>> = Vec::with_capacity(unary.len());
    for (t, layer) in unary.iter().enumerate().skip(1) {
        let mut next = Vec::with_capacity(layer.len());
        let mut from = Vec::with_capacity(layer.len());
        for (j, own) in layer.iter().enumerate() {
            let mut best = (f64::INFINITY, 0);
            for (i, before) in cost.iter().enumerate() {
                let total = before + step(t, i, j);
                if total < best.0 {
                    best = (total, i);
                }
            }
            next.push(best.0 + own);
            from.push(best.1);
        }
        cost = next;
        back.push(from);
    }
    let mut at = cost
        .iter()
        .enumerate()
        .fold(
            (0, f64::INFINITY),
            |best, (i, c)| {
                if *c < best.1 { (i, *c) } else { best }
            },
        )
        .0;
    let mut path = vec![at; unary.len()];
    for (t, from) in back.iter().enumerate().rev() {
        at = from.get(at).copied().unwrap_or(0);
        path[t] = at;
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_solve_matches_a_known_system() {
        let mut a = vec![4.0, 2.0, 0.0, 2.0, 5.0, 1.0, 0.0, 1.0, 3.0];
        let mut b = vec![8.0, 15.0, 11.0];
        assert!(solve_spd(&mut a, &mut b));
        for (got, want) in b.iter().zip([1.0, 2.0, 3.0]) {
            assert!((got - want).abs() < 1e-12, "{b:?}");
        }
        assert!(!solve_spd(&mut [0.0], &mut [1.0]));
    }

    #[test]
    fn smoother_keeps_lines_and_fills_holes() {
        let mut weights = vec![1.0; 20];
        for w in &mut weights[7..12] {
            *w = 0.0;
        }
        let mut y: Vec<f64> = (0..20).map(|i| 2.0 + 0.5 * i as f64).collect();
        for v in &mut y[7..12] {
            *v = -100.0;
        }
        Smoother::new(&weights, 5.0, Penalty::Second).apply(&mut y);
        for (i, v) in y.iter().enumerate() {
            assert!((v - (2.0 + 0.5 * i as f64)).abs() < 1e-5, "{i}: {v}");
        }
    }

    #[test]
    fn smoother_halves_the_cutoff_frequency() {
        let (rate, cutoff) = (60.0, 6.0);
        let lambda = lambda_for_cutoff(cutoff, rate);
        let wave = |i: usize| (std::f64::consts::TAU * cutoff * i as f64 / rate).sin();
        let mut y: Vec<f64> = (0..600).map(wave).collect();
        Smoother::new(&vec![1.0; 600], lambda, Penalty::Second).apply(&mut y);
        let peak = y[200..400].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((peak - 0.5).abs() < 0.03, "{peak}");
    }

    #[test]
    fn path_prefers_the_cheap_route() {
        let unary = vec![vec![0.0, 0.1], vec![5.0, 0.0], vec![0.0, 0.3]];
        let path = cheapest_path(&unary, |_, i, j| if i == j { 0.0 } else { 1.0 });
        assert_eq!(path, vec![1, 1, 1]);
        assert!(cheapest_path(&[], |_, _, _| 0.0).is_empty());
    }
}
