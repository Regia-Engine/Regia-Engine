// SPDX-License-Identifier: MPL-2.0
//! A dense `L D Lᵀ` factorization for the generalized mass matrix.
//!
//! The mass matrix of a tree is symmetric and positive definite, so it factors without pivoting.
//! The work is done in `f64` with plain additions, multiplications and divisions in a fixed order:
//! the result is the same bits on every host, and a long chain with a heavy end keeps enough
//! digits. All storage is sized once, at construction.

/// Pivots at or below this fraction of their diagonal entry count as zero.
const PIVOT_FLOOR: f64 = 1.0e-12;

/// Storage and result of the factorization of one `n × n` matrix.
#[derive(Clone, Debug)]
pub(super) struct Factor {
    n: usize,
    /// Row-major. After [`Factor::decompose`] the strict lower triangle holds `L`; the diagonal
    /// holds `D`.
    l: Vec<f64>,
    /// Reciprocals of `D`; zero for a pivot that counted as zero.
    inv_d: Vec<f64>,
}

impl Factor {
    /// Storage for an `n × n` matrix.
    pub(super) fn new(n: usize) -> Self {
        Self {
            n,
            l: vec![0.0; n * n],
            inv_d: vec![0.0; n],
        }
    }

    /// Copies the lower triangle of the row-major `matrix`, to be changed with
    /// [`Factor::add_diagonal`] and then factored with [`Factor::decompose`].
    pub(super) fn load(&mut self, matrix: &[f64]) {
        self.l.copy_from_slice(matrix);
    }

    /// Adds `value` to diagonal entry `k` of the loaded matrix.
    pub(super) fn add_diagonal(&mut self, k: usize, value: f64) {
        self.l[k * self.n + k] += value;
    }

    /// Factors the loaded matrix in place.
    ///
    /// A pivot that is not positive, or is lost to rounding, is treated as an immovable coordinate:
    /// [`Factor::solve`] then returns zero for it instead of a huge or non-finite value.
    pub(super) fn decompose(&mut self) {
        let n = self.n;
        for j in 0..n {
            let diagonal = self.l[j * n + j];
            let mut d = diagonal;
            for k in 0..j {
                let ljk = self.l[j * n + k];
                d -= ljk * ljk * self.l[k * n + k];
            }
            let usable = d.is_finite() && diagonal > 0.0 && d > PIVOT_FLOOR * diagonal;
            self.l[j * n + j] = if usable { d } else { 0.0 };
            let inv = if usable { 1.0 / d } else { 0.0 };
            self.inv_d[j] = inv;
            for i in j + 1..n {
                let mut x = self.l[i * n + j];
                for k in 0..j {
                    x -= self.l[i * n + k] * self.l[j * n + k] * self.l[k * n + k];
                }
                self.l[i * n + j] = x * inv;
            }
        }
    }

    /// Replaces `b` with the solution `x` of `A x = b` for the factored `A`.
    pub(super) fn solve(&self, b: &mut [f64]) {
        let n = self.n;
        for i in 0..n {
            let mut x = b[i];
            for (l, y) in self.l[i * n..i * n + i].iter().zip(&b[..i]) {
                x -= l * y;
            }
            b[i] = x;
        }
        for (x, inv) in b.iter_mut().zip(&self.inv_d) {
            *x *= inv;
        }
        for i in (0..n).rev() {
            let mut x = b[i];
            for (k, y) in b.iter().enumerate().skip(i + 1) {
                x -= self.l[k * n + i] * y;
            }
            b[i] = x;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Factor;

    #[test]
    fn solves_a_positive_definite_system() {
        let a = [4.0, 2.0, 0.6, 2.0, 5.0, 1.0, 0.6, 1.0, 3.0];
        let mut factor = Factor::new(3);
        factor.load(&a);
        factor.decompose();
        let x = [1.0, -2.0, 0.5];
        let mut b = [0.0; 3];
        for (i, out) in b.iter_mut().enumerate() {
            *out = a[i * 3] * x[0] + a[i * 3 + 1] * x[1] + a[i * 3 + 2] * x[2];
        }
        factor.solve(&mut b);
        for (got, want) in b.iter().zip(&x) {
            assert!((got - want).abs() < 1.0e-12, "{got} vs {want}");
        }
    }

    #[test]
    fn a_massless_coordinate_solves_to_zero() {
        let a = [2.0, 0.0, 0.0, 0.0];
        let mut factor = Factor::new(2);
        factor.load(&a);
        factor.decompose();
        let mut b = [4.0, 7.0];
        factor.solve(&mut b);
        assert_eq!(b, [2.0, 0.0]);
    }
}
