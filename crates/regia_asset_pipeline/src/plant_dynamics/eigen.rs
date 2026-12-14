// SPDX-License-Identifier: MPL-2.0
//! Dense symmetric eigen solver for the plant modal cook (spec 141 § 3.3): the generalized problem
//! `K φ = ω² M φ` reduced by the Cholesky factor of `M` (`C = L⁻¹ K L⁻ᵀ`, `φ = L⁻ᵀ y`), Householder
//! tridiagonalization of `C` with the reflections accumulated, then implicit QL sweeps with a
//! Wilkinson shift and Givens rotations chasing the bulge up the band. Matrices are row-major `n × n`
//! `f64`. Written from G. H. Golub, C. F. Van Loan, *Matrix Computations*, 4th ed., § 4.2 (Cholesky),
//! § 5.1 (Householder vectors, Givens rotations) and § 8.3 (tridiagonalization, the implicit shifted
//! symmetric step); the QL ordering is that step mirrored so eigenvalues deflate at the top of the
//! active block. Original code (ADR-10974).

/// Why the solve failed.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum EigenError {
    /// The mass matrix is not symmetric positive definite (a degree of freedom moves no mass).
    #[error("the mass matrix is not positive definite (pivot {pivot} is {value:e})")]
    NotPositiveDefinite {
        /// The failing pivot index.
        pivot: usize,
        /// The pivot value.
        value: f64,
    },
    /// A matrix is not `n × n`, or holds a non-finite value.
    #[error("bad matrix: {0}")]
    BadInput(String),
    /// The QL iteration did not converge (never seen on finite symmetric input).
    #[error("the QL iteration did not converge after {0} sweeps")]
    NoConvergence(usize),
}

/// Eigenpairs, eigenvalues ascending.
#[derive(Clone, Debug, PartialEq)]
pub struct EigenPairs {
    /// The dimension.
    pub n: usize,
    /// Eigenvalues (`ω²` for the generalized problem), ascending.
    pub values: Vec<f64>,
    /// Eigenvectors, vector-major: vector `k` is `vectors[k * n..(k + 1) * n]`.
    pub vectors: Vec<f64>,
}

impl EigenPairs {
    /// Eigenvector `k`.
    pub fn vector(&self, k: usize) -> &[f64] {
        &self.vectors[k * self.n..(k + 1) * self.n]
    }
}

fn check(a: &[f64], n: usize, what: &str) -> Result<(), EigenError> {
    if a.len() != n * n {
        return Err(EigenError::BadInput(format!(
            "{what} has {} entries, expected {}",
            a.len(),
            n * n
        )));
    }
    if a.iter().any(|v| !v.is_finite()) {
        return Err(EigenError::BadInput(format!("{what} holds a non-finite value")));
    }
    Ok(())
}

/// The lower Cholesky factor `L` of a symmetric positive definite `a` (`a = L Lᵀ`), row-major with
/// zeros above the diagonal.
///
/// # Errors
///
/// [`EigenError::NotPositiveDefinite`] at the first non-positive pivot.
pub fn cholesky(a: &[f64], n: usize) -> Result<Vec<f64>, EigenError> {
    check(a, n, "the mass matrix")?;
    let mut l = vec![0.0; n * n];
    for j in 0..n {
        let row_j = j * n;
        let mut d = a[row_j + j];
        for k in 0..j {
            d -= l[row_j + k] * l[row_j + k];
        }
        if d <= 0.0 || !d.is_finite() {
            return Err(EigenError::NotPositiveDefinite { pivot: j, value: d });
        }
        let d = d.sqrt();
        l[row_j + j] = d;
        for i in j + 1..n {
            let row_i = i * n;
            let mut s = a[row_i + j];
            for k in 0..j {
                s -= l[row_i + k] * l[row_j + k];
            }
            l[row_i + j] = s / d;
        }
    }
    Ok(l)
}

/// Solves `L x = b` in place for each column of the row-major `n × m` block `b` (forward
/// substitution with the lower factor).
fn forward_columns(l: &[f64], n: usize, b: &mut [f64], m: usize) {
    for i in 0..n {
        let li = &l[i * n..i * n + i];
        let inv = 1.0 / l[i * n + i];
        for c in 0..m {
            let mut s = b[i * m + c];
            for (k, lik) in li.iter().enumerate() {
                s -= lik * b[k * m + c];
            }
            b[i * m + c] = s * inv;
        }
    }
}

/// Solves `Lᵀ x = y` in place (back substitution with the transposed lower factor).
fn back_transposed(l: &[f64], n: usize, y: &mut [f64]) {
    for i in (0..n).rev() {
        let tail: f64 = (i + 1..n).map(|k| l[k * n + i] * y[k]).sum();
        y[i] = (y[i] - tail) / l[i * n + i];
    }
}

/// Eigenpairs of the symmetric `a` (row-major `n × n`; only symmetric input is meaningful).
///
/// # Errors
///
/// [`EigenError::BadInput`] for a wrong size or a non-finite entry,
/// [`EigenError::NoConvergence`] if the QL sweeps do not converge.
pub fn symmetric_eigen(a: &[f64], n: usize) -> Result<EigenPairs, EigenError> {
    check(a, n, "the matrix")?;
    let mut t = a.to_vec();
    let mut z = tridiagonalize(&mut t, n);
    implicit_ql(&mut t, &mut z, n)?;
    // Eigenvalues are the diagonal; eigenvectors the columns of `z`. Sort ascending, then fix each
    // vector's sign (its largest-magnitude entry positive) so the output is deterministic.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&i, &j| t[i * n + i].total_cmp(&t[j * n + j]).then(i.cmp(&j)));
    let mut values = Vec::with_capacity(n);
    let mut vectors = Vec::with_capacity(n * n);
    for &c in &order {
        values.push(t[c * n + c]);
        let start = vectors.len();
        vectors.extend((0..n).map(|r| z[r * n + c]));
        orient(&mut vectors[start..]);
    }
    Ok(EigenPairs { n, values, vectors })
}

/// Flips `v` so its largest-magnitude entry (the first one on a tie) is positive.
fn orient(v: &mut [f64]) {
    let mut best = 0.0f64;
    let mut sign = 1.0;
    for x in v.iter() {
        if x.abs() > best {
            best = x.abs();
            sign = x.signum();
        }
    }
    if sign < 0.0 {
        for x in v.iter_mut() {
            *x = -*x;
        }
    }
}

/// Reduces the symmetric `a` to tridiagonal form in place by Householder reflections
/// (`T = Qᵀ A Q`) and returns `Q` (row-major). Entries outside the band are left exactly zero.
fn tridiagonalize(a: &mut [f64], n: usize) -> Vec<f64> {
    let mut q = vec![0.0; n * n];
    for i in 0..n {
        q[i * n + i] = 1.0;
    }
    let mut v = vec![0.0; n];
    let mut p = vec![0.0; n];
    for k in 0..n.saturating_sub(2) {
        // x = a[k+1.., k]; reflect it onto ±|x| e_1.
        let m = n - k - 1;
        let x0 = a[(k + 1) * n + k];
        let mut norm2 = 0.0;
        for i in k + 1..n {
            norm2 += a[i * n + k] * a[i * n + k];
        }
        let tail = norm2 - x0 * x0;
        if tail <= f64::MIN_POSITIVE {
            continue;
        }
        let norm = norm2.sqrt();
        let alpha = if x0 > 0.0 { -norm } else { norm };
        let vs = &mut v[..m];
        for (j, vj) in vs.iter_mut().enumerate() {
            *vj = a[(k + 1 + j) * n + k];
        }
        vs[0] = x0 - alpha;
        let vtv: f64 = vs.iter().map(|x| x * x).sum();
        let beta = 2.0 / vtv;
        // Trailing block B = a[k+1.., k+1..]: B ← H B H with H = I − β v vᵀ, through
        // p = β B v, w = p − (β pᵀv / 2) v, B ← B − v wᵀ − w vᵀ.
        let ps = &mut p[..m];
        for (r, pr) in ps.iter_mut().enumerate() {
            let row = (k + 1 + r) * n + k + 1;
            let mut s = 0.0;
            for (c, vc) in vs.iter().enumerate() {
                s += a[row + c] * vc;
            }
            *pr = beta * s;
        }
        let ptv: f64 = ps.iter().zip(vs.iter()).map(|(a, b)| a * b).sum();
        let half = 0.5 * beta * ptv;
        for (pr, vr) in ps.iter_mut().zip(vs.iter()) {
            *pr -= half * vr;
        }
        for (r, (vr, wr)) in vs.iter().zip(ps.iter()).enumerate() {
            let row = (k + 1 + r) * n + k + 1;
            for ((ac, pc), vc) in a[row..row + m].iter_mut().zip(ps.iter()).zip(vs.iter()) {
                *ac -= vr * pc + wr * vc;
            }
        }
        // The column and row k: the reflected x is α e_1.
        a[(k + 1) * n + k] = alpha;
        a[k * n + k + 1] = alpha;
        for i in k + 2..n {
            a[i * n + k] = 0.0;
            a[k * n + i] = 0.0;
        }
        // Q ← Q H on columns k+1..n.
        for r in 0..n {
            let row = r * n + k + 1;
            let mut s = 0.0;
            for (c, vc) in vs.iter().enumerate() {
                s += q[row + c] * vc;
            }
            let s = beta * s;
            for (c, vc) in vs.iter().enumerate() {
                q[row + c] -= s * vc;
            }
        }
    }
    q
}

/// A Givens similarity on index pair `(i, j)` that zeroes the `j` entry of the vector whose `(i, j)`
/// entries are `(x, z)`: rows `i, j` of `t` take `Gᵀ`, columns take `G`, over the band window
/// `lo..=hi`; `z_vec` (row-major, all rows) takes `G` on its columns `i, j` (an empty `z_vec`
/// accumulates nothing: eigenvalues only).
fn givens(
    t: &mut [f64],
    z_vec: &mut [f64],
    n: usize,
    (i, j): (usize, usize),
    (x, z): (f64, f64),
    (lo, hi): (usize, usize),
) {
    let r = x.hypot(z);
    if r == 0.0 {
        return;
    }
    let (c, s) = (x / r, -z / r);
    for col in lo..=hi {
        let (a, b) = (t[i * n + col], t[j * n + col]);
        t[i * n + col] = c * a - s * b;
        t[j * n + col] = s * a + c * b;
    }
    for row in lo..=hi {
        let (a, b) = (t[row * n + i], t[row * n + j]);
        t[row * n + i] = c * a - s * b;
        t[row * n + j] = s * a + c * b;
    }
    // The two passes round the upper and lower entries differently; left alone, a lower
    // off-diagonal sticks at rounding noise just above the deflation test while the sweep works
    // on the upper one, and the block never deflates. Keep the window exactly symmetric.
    for row in lo..=hi {
        for col in row + 1..=hi {
            let v = 0.5 * (t[row * n + col] + t[col * n + row]);
            t[row * n + col] = v;
            t[col * n + row] = v;
        }
    }
    if z_vec.is_empty() {
        return;
    }
    for row in 0..n {
        let (a, b) = (z_vec[row * n + i], z_vec[row * n + j]);
        z_vec[row * n + i] = c * a - s * b;
        z_vec[row * n + j] = s * a + c * b;
    }
}

/// Diagonalizes the tridiagonal `t` (dense storage) by implicit QL sweeps, accumulating the
/// rotations into `z`. Each sweep works on the unreduced block `l..=m`: the shift is the eigenvalue
/// of the top 2 × 2 block nearer its first diagonal entry (Wilkinson), the first rotation is set by
/// the block's last column of `T − μI`, and the following rotations chase the bulge upward.
fn implicit_ql(t: &mut [f64], z: &mut [f64], n: usize) -> Result<(), EigenError> {
    let max_sweeps = 60 * n.max(1);
    let mut sweeps = 0usize;
    let small = |t: &[f64], k: usize| {
        let off = t[(k + 1) * n + k].abs();
        off <= f64::EPSILON * (t[k * n + k].abs() + t[(k + 1) * n + k + 1].abs()) || off < f64::MIN_POSITIVE
    };
    for l in 0..n {
        loop {
            // The first negligible off-diagonal entry at or below l closes the block.
            let mut m = l;
            while m + 1 < n && !small(t, m) {
                m += 1;
            }
            if m + 1 < n {
                t[(m + 1) * n + m] = 0.0;
                t[m * n + m + 1] = 0.0;
            }
            if m == l {
                break;
            }
            sweeps += 1;
            if sweeps > max_sweeps {
                return Err(EigenError::NoConvergence(sweeps));
            }
            let (a, b, c) = (t[l * n + l], t[(l + 1) * n + l], t[(l + 1) * n + l + 1]);
            let delta = 0.5 * (c - a);
            let sign = if delta >= 0.0 { 1.0 } else { -1.0 };
            let denom = delta + sign * delta.hypot(b);
            let mu = if denom == 0.0 { a } else { a - b * b / denom };
            // First rotation: plane (m, m−1) from the last column of T − μI.
            let x = t[m * n + m] - mu;
            let zz = t[(m - 1) * n + m];
            givens(
                t,
                z,
                n,
                (m, m - 1),
                (x, zz),
                ((m - 1).saturating_sub(1).max(l), m),
            );
            // Chase the bulge t[k][k+2] up: plane (k+1, k).
            let mut k = m - 1;
            while k > l {
                let k0 = k - 1;
                let x = t[k * n + k + 1];
                let bulge = t[k0 * n + k + 1];
                givens(
                    t,
                    z,
                    n,
                    (k, k0),
                    (x, bulge),
                    (k0.saturating_sub(1).max(l), (k + 1).min(m)),
                );
                t[k0 * n + k + 1] = 0.0;
                t[(k + 1) * n + k0] = 0.0;
                k = k0;
            }
        }
    }
    Ok(())
}

/// The generalized symmetric-definite eigenproblem `K φ = λ M φ` (`λ = ω²`), all `n` pairs,
/// eigenvalues ascending, eigenvectors mass-normalized (`φᵀ M φ = 1`).
///
/// # Errors
///
/// [`EigenError::NotPositiveDefinite`] when `M` is not SPD; [`EigenError::BadInput`] or
/// [`EigenError::NoConvergence`] as [`symmetric_eigen`].
pub fn generalized_eigen(k: &[f64], m: &[f64], n: usize) -> Result<EigenPairs, EigenError> {
    let _span = tracing::trace_span!("plant_dynamics::generalized_eigen", n).entered();
    check(k, n, "the stiffness matrix")?;
    let l = cholesky(m, n)?;
    // C = L⁻¹ K L⁻ᵀ: Y = L⁻¹ K, then C = L⁻¹ Yᵀ (K symmetric, so Yᵀ = K L⁻ᵀ).
    let mut y = k.to_vec();
    forward_columns(&l, n, &mut y, n);
    let mut yt = vec![0.0; n * n];
    for r in 0..n {
        for c in 0..n {
            yt[c * n + r] = y[r * n + c];
        }
    }
    forward_columns(&l, n, &mut yt, n);
    // Symmetrize the rounding.
    for r in 0..n {
        for c in r + 1..n {
            let v = 0.5 * (yt[r * n + c] + yt[c * n + r]);
            yt[r * n + c] = v;
            yt[c * n + r] = v;
        }
    }
    let mut pairs = symmetric_eigen(&yt, n)?;
    for idx in 0..n {
        let v = &mut pairs.vectors[idx * n..(idx + 1) * n];
        back_transposed(&l, n, v);
        orient(v);
    }
    Ok(pairs)
}

/// The lowest `count` pairs of `K φ = λ M φ` for a diagonal `K` (`k_diag`, the rig's joint
/// springs), eigenvalues ascending, eigenvectors mass-normalized (`φᵀ M φ = 1`) and oriented as
/// [`generalized_eigen`] orients them (largest-magnitude entry positive).
///
/// With `S = K^½` the problem is the standard `A x = θ x`, `A = S⁻¹ M S⁻¹`, `θ = 1 / λ`,
/// `φ = S⁻¹ x / √θ`, and the lowest frequencies are the largest `θ`. The solve reduces `A` to
/// tridiagonal `T` by Householder reflections (lower triangle only, reflections kept, not
/// accumulated), takes every eigenvalue of `T` by implicit QL without vectors, finds the `count`
/// wanted vectors of `T` by inverse iteration (vectors of eigenvalues within `10⁻³ ‖T‖` of each
/// other orthogonalized against each other, so repeated eigenvalues get independent vectors), and
/// applies the reflections to them: about `4n³/3` flops instead of the full solve's `O(10 n³)`.
/// Each pair is checked against `A` (`‖A x − θ x‖ ≤ 10⁻⁹ θ + 10⁻¹³ θ_max`, `x` unit); if any
/// misses, or `K` is not positive and finite, the full dense [`generalized_eigen`] answers instead
/// and keeps its lowest `count` pairs. Deterministic: seeded start vectors and a fixed operation
/// order. Original code (ADR-11324) written from G. H. Golub, C. F. Van Loan, *Matrix
/// Computations*, 4th ed., § 4.3 (banded LU with partial pivoting), § 8.3 (tridiagonalization,
/// implicit QL) and § 8.2.2 (inverse iteration); B. N. Parlett, *The Symmetric Eigenvalue Problem*,
/// SIAM 1998, § 4.3 (inverse iteration, clusters).
///
/// # Errors
///
/// [`EigenError::BadInput`] when `k_diag` is not length `n` or `M` is not `n × n` and finite; the
/// dense solve's errors when it answers.
pub fn lowest_generalized_eigen_diagonal(
    k_diag: &[f64],
    m: &[f64],
    n: usize,
    count: usize,
) -> Result<EigenPairs, EigenError> {
    let _span = tracing::trace_span!("plant_dynamics::lowest_eigen", n, count).entered();
    if k_diag.len() != n {
        return Err(EigenError::BadInput(format!(
            "the stiffness diagonal has {} entries, expected {n}",
            k_diag.len()
        )));
    }
    check(m, n, "the mass matrix")?;
    let count = count.min(n);
    if let Some(pairs) = selected_lowest_diagonal(k_diag, m, n, count) {
        return Ok(pairs);
    }
    lowest_dense(k_diag, m, n, count)
}

/// The full dense solve of a diagonal-`K` problem, its lowest `count` pairs kept.
///
/// # Errors
///
/// As [`generalized_eigen`].
pub fn lowest_dense(k_diag: &[f64], m: &[f64], n: usize, count: usize) -> Result<EigenPairs, EigenError> {
    if k_diag.len() != n {
        return Err(EigenError::BadInput(format!(
            "the stiffness diagonal has {} entries, expected {n}",
            k_diag.len()
        )));
    }
    let mut k = vec![0.0; n * n];
    for (i, kd) in k_diag.iter().enumerate() {
        k[i * n + i] = *kd;
    }
    let count = count.min(n);
    let mut pairs = generalized_eigen(&k, m, n)?;
    pairs.values.truncate(count);
    pairs.vectors.truncate(count * n);
    Ok(pairs)
}

/// The selected-pairs path of [`lowest_generalized_eigen_diagonal`] alone: `None` when `K` is not
/// positive and finite, the inputs are not `n` / `n × n`, a pair misses the residual bound, or
/// `count` is 0 or above `n` (the caller then solves densely).
pub fn selected_lowest_diagonal(k_diag: &[f64], m: &[f64], n: usize, count: usize) -> Option<EigenPairs> {
    let _span = tracing::trace_span!("plant_dynamics::selected_eigen", n, count).entered();
    if count == 0 || count > n || k_diag.len() != n || m.len() != n * n {
        return None;
    }
    if k_diag.iter().any(|k| !(k.is_finite() && *k > 0.0)) || m.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let inv_s: Vec<f64> = k_diag.iter().map(|k| 1.0 / k.sqrt()).collect();
    let mut a = vec![0.0; n * n];
    for r in 0..n {
        for c in r..n {
            let v = 0.5 * (m[r * n + c] + m[c * n + r]) * inv_s[r] * inv_s[c];
            a[r * n + c] = v;
            a[c * n + r] = v;
        }
    }
    let (d, e, reflectors) = tridiagonal_reflectors(&a, n);
    // Every eigenvalue of T (QL without vectors on a dense copy of the band).
    let mut t = vec![0.0; n * n];
    for i in 0..n {
        t[i * n + i] = d[i];
        if i + 1 < n {
            t[(i + 1) * n + i] = e[i];
            t[i * n + i + 1] = e[i];
        }
    }
    implicit_ql(&mut t, &mut [], n).ok()?;
    let mut theta: Vec<f64> = (0..n).map(|i| t[i * n + i]).collect();
    theta.sort_by(|x, y| y.total_cmp(x));
    theta.truncate(count);
    let t_norm = (0..n)
        .map(|i| {
            d[i].abs() + if i > 0 { e[i - 1].abs() } else { 0.0 } + if i + 1 < n { e[i].abs() } else { 0.0 }
        })
        .fold(0.0f64, f64::max);
    let theta_max = theta[0];
    if theta_max.is_nan() || theta_max <= 0.0 || theta_max.is_infinite() {
        return None;
    }
    let tiny = f64::EPSILON * t_norm;
    let cluster = 1e-3 * t_norm;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut ys: Vec<Vec<f64>> = Vec::with_capacity(count);
    let mut group_start = 0usize;
    for (j, &th) in theta.iter().enumerate() {
        if th.is_nan() || th <= 0.0 {
            return None;
        }
        if j > 0 && theta[j - 1] - th > cluster {
            group_start = j;
        }
        let mut y = seeded_vector(&mut rng, n);
        normalize(&mut y)?;
        for _ in 0..3 {
            y = solve_shifted_tridiagonal(&d, &e, th, &y, tiny);
            for prev in &ys[group_start..j] {
                let c = dot(prev, &y);
                for (a, b) in y.iter_mut().zip(prev) {
                    *a -= c * b;
                }
            }
            normalize(&mut y)?;
        }
        ys.push(y);
    }
    let mut values = Vec::with_capacity(count);
    let mut vectors = Vec::with_capacity(count * n);
    for (y, &th) in ys.iter_mut().zip(&theta) {
        // x = Q y, Q = H_0 H_1 ⋯: the last reflection first.
        for (k, refl) in reflectors.iter().enumerate().rev() {
            if let Some((v, beta)) = refl {
                let tail = &mut y[k + 1..];
                let c = beta * dot(v, tail);
                for (a, b) in tail.iter_mut().zip(v) {
                    *a -= c * b;
                }
            }
        }
        normalize(y)?;
        let ax = sym_mat_vec(&a, n, y);
        let res = ax
            .iter()
            .zip(y.iter())
            .map(|(p, x)| (p - th * x) * (p - th * x))
            .sum::<f64>()
            .sqrt();
        if res.is_nan() || res > 1e-9 * th + 1e-13 * theta_max {
            return None;
        }
        let scale = 1.0 / th.sqrt();
        let start = vectors.len();
        vectors.extend(y.iter().zip(&inv_s).map(|(x, s)| x * s * scale));
        orient(&mut vectors[start..]);
        values.push(1.0 / th);
    }
    Some(EigenPairs { n, values, vectors })
}

/// One Householder reflection `H = I − β v vᵀ` acting on entries `k + 1..` (`None`: the column
/// needed none).
type Reflector = Option<(Vec<f64>, f64)>;

/// Reduces the symmetric `a` to tridiagonal form, working on the lower triangle only: the diagonal,
/// the subdiagonal and the reflections `H_k` with `T = Qᵀ A Q`, `Q = H_0 H_1 ⋯ H_{n−3}`.
fn tridiagonal_reflectors(a: &[f64], n: usize) -> (Vec<f64>, Vec<f64>, Vec<Reflector>) {
    let _span = tracing::trace_span!("plant_dynamics::tridiagonalize", n).entered();
    let mut a = a.to_vec();
    let mut reflectors: Vec<Reflector> = Vec::with_capacity(n.saturating_sub(2));
    let mut e = vec![0.0; n.saturating_sub(1)];
    let mut p = vec![0.0; n];
    for k in 0..n.saturating_sub(2) {
        let m = n - k - 1;
        let x0 = a[(k + 1) * n + k];
        let norm2: f64 = (k + 1..n).map(|i| a[i * n + k] * a[i * n + k]).sum();
        if norm2 - x0 * x0 <= f64::MIN_POSITIVE {
            e[k] = x0;
            reflectors.push(None);
            continue;
        }
        let norm = norm2.sqrt();
        let alpha = if x0 > 0.0 { -norm } else { norm };
        let mut v: Vec<f64> = (k + 1..n).map(|i| a[i * n + k]).collect();
        v[0] = x0 - alpha;
        let beta = 2.0 / dot(&v, &v);
        // p = β B v from B's lower triangle (row r holds B[r][..=r]).
        let ps = &mut p[..m];
        ps.fill(0.0);
        for r in 0..m {
            let row = (k + 1 + r) * n + k + 1;
            let below = &a[row..row + r];
            let brr = a[row + r];
            ps[r] += dot(below, &v[..r]) + brr * v[r];
            let vr = v[r];
            for (pc, bc) in ps[..r].iter_mut().zip(below) {
                *pc += bc * vr;
            }
        }
        for pr in ps.iter_mut() {
            *pr *= beta;
        }
        let half = 0.5 * beta * dot(ps, &v);
        for (pr, vr) in ps.iter_mut().zip(&v) {
            *pr -= half * vr;
        }
        // B ← B − v wᵀ − w vᵀ on the lower triangle (w is now in `ps`).
        for r in 0..m {
            let row = (k + 1 + r) * n + k + 1;
            let (vr, wr) = (v[r], ps[r]);
            for ((bc, wc), vc) in a[row..=row + r].iter_mut().zip(&ps[..=r]).zip(&v[..=r]) {
                *bc -= vr * wc + wr * vc;
            }
        }
        e[k] = alpha;
        reflectors.push(Some((v, beta)));
    }
    if n >= 2 {
        e[n - 2] = a[(n - 1) * n + n - 2];
    }
    let d = (0..n).map(|i| a[i * n + i]).collect();
    (d, e, reflectors)
}

/// Solves `(T − θ I) x = b` for the symmetric tridiagonal `T` (diagonal `d`, off-diagonal `e`) by
/// Gaussian elimination with partial pivoting (fill-in on a second superdiagonal); a pivot smaller
/// than `tiny` is replaced by `±tiny`, so a shift at an eigenvalue gives a large, finite solution.
fn solve_shifted_tridiagonal(d: &[f64], e: &[f64], theta: f64, b: &[f64], tiny: f64) -> Vec<f64> {
    let n = d.len();
    let clamp = |x: f64| {
        if x.abs() < tiny {
            if x < 0.0 { -tiny } else { tiny }
        } else {
            x
        }
    };
    let mut dd: Vec<f64> = d.iter().map(|x| x - theta).collect();
    let mut du = e.to_vec();
    let mut dl = e.to_vec();
    let mut du2 = vec![0.0; n];
    let mut swapped = vec![false; n];
    for i in 0..n.saturating_sub(1) {
        if dd[i].abs() >= dl[i].abs() {
            dd[i] = clamp(dd[i]);
            let f = dl[i] / dd[i];
            dl[i] = f;
            dd[i + 1] -= f * du[i];
        } else {
            let f = dd[i] / dl[i];
            dd[i] = dl[i];
            dl[i] = f;
            let t = du[i];
            du[i] = dd[i + 1];
            dd[i + 1] = t - f * dd[i + 1];
            if i + 2 < n {
                du2[i] = du[i + 1];
                du[i + 1] *= -f;
            }
            swapped[i] = true;
        }
    }
    if n > 0 {
        dd[n - 1] = clamp(dd[n - 1]);
    }
    let mut y = b.to_vec();
    for i in 0..n.saturating_sub(1) {
        if swapped[i] {
            let t = y[i];
            y[i] = y[i + 1];
            y[i + 1] = t - dl[i] * y[i];
        } else {
            y[i + 1] -= dl[i] * y[i];
        }
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut s = y[i];
        if i + 1 < n {
            s -= du[i] * x[i + 1];
        }
        if i + 2 < n {
            s -= du2[i] * x[i + 2];
        }
        x[i] = s / dd[i];
    }
    x
}

/// Scales `v` to unit length; `None` for a zero or non-finite vector.
fn normalize(v: &mut [f64]) -> Option<()> {
    let norm = dot(v, v).sqrt();
    if norm.is_nan() || norm <= 0.0 || norm.is_infinite() {
        return None;
    }
    for x in v.iter_mut() {
        *x /= norm;
    }
    Some(())
}

/// A seeded vector of entries in `[-1, 1)` (xorshift64*).
fn seeded_vector(state: &mut u64, n: usize) -> Vec<f64> {
    (0..n)
        .map(|_| {
            *state ^= *state >> 12;
            *state ^= *state << 25;
            *state ^= *state >> 27;
            let bits = state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11;
            (bits as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        })
        .collect()
}

/// `a · b` with four running sums (a fixed order, so the result is deterministic).
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let (ac, ar) = a.as_chunks::<4>();
    let (bc, br) = b.as_chunks::<4>();
    let mut s = [0.0f64; 4];
    for (x, y) in ac.iter().zip(bc) {
        for ((s, x), y) in s.iter_mut().zip(x).zip(y) {
            *s += x * y;
        }
    }
    let tail: f64 = ar.iter().zip(br).map(|(x, y)| x * y).sum();
    (s[0] + s[1]) + (s[2] + s[3]) + tail
}

/// `A w` for the symmetric row-major `a` (row `j` is column `j`, so the loop is a sum of rows).
fn sym_mat_vec(a: &[f64], n: usize, w: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0; n];
    for (row, &wj) in a.chunks_exact(n).zip(w) {
        if wj != 0.0 {
            for (yi, aji) in y.iter_mut().zip(row) {
                *yi += aji * wj;
            }
        }
    }
    y
}
