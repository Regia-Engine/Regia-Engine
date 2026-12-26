// SPDX-License-Identifier: MPL-2.0
//! Linear maps applied to oriented Gaussians with view-dependent color.
//!
//! A Gaussian with mean `p` and covariance `C = R S² Rᵀ` under `x ↦ L x + t` has mean `L p + t` and
//! covariance `L C Lᵀ`. A rotation (or an axis change) times a uniform scale keeps the ellipsoid's
//! axes, so it composes with the quaternion directly; per-axis scales need a new eigenbasis.
//!
//! Color is a function on the sphere of directions, `f(d) = Σ cᵢ Yᵢ(d)`. An orthogonal map `Q`
//! turns it into `f(Qᵀ d)`, whose coefficients in the same band are `c'ᵢ = Σⱼ Dᵢⱼ cⱼ` with
//! `Dᵢⱼ = ∫ Yᵢ(d) Yⱼ(Qᵀ d) dΩ`, because the basis is orthonormal and every band is closed under
//! orthogonal maps. The integrand is a polynomial of degree 6 at most, so a product rule of four
//! Gauss–Legendre nodes in `z` and eight equal steps in azimuth integrates it exactly. The same rule
//! holds for reflections, which an axis change between a left- and a right-handed system needs.
use regia_asset::gaussian_splats::GaussianSplat;

/// Columns of a 3×3 matrix.
pub(super) type Mat3 = [[f64; 3]; 3];

pub(super) const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// The smallest standard deviation an import writes, in meters: a flat splat's zero axis is legal in
/// some sources, and the splat asset needs a positive one.
pub(super) const MIN_SCALE: f32 = 1.0e-7;

/// Relative tolerance for "the axes are orthogonal" and "the axis scales are equal": node matrices
/// are stored as `f32` and multiplied down the hierarchy.
const AXIS_TOLERANCE: f64 = 1.0e-4;

pub(super) fn mul_vec(m: &Mat3, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[0][r] * v[0] + m[1][r] * v[1] + m[2][r] * v[2])
}

pub(super) fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    b.map(|column| mul_vec(a, column))
}

fn transpose(m: &Mat3) -> Mat3 {
    std::array::from_fn(|c| std::array::from_fn(|r| m[r][c]))
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn determinant(m: &Mat3) -> f64 {
    dot(cross(m[0], m[1]), m[2])
}

/// The rotation matrix of a unit XYZW quaternion.
pub(super) fn quat_to_mat([x, y, z, w]: [f64; 4]) -> Mat3 {
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y + z * w),
            2.0 * (x * z - y * w),
        ],
        [
            2.0 * (x * y - z * w),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z + x * w),
        ],
        [
            2.0 * (x * z + y * w),
            2.0 * (y * z - x * w),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

/// The unit XYZW quaternion of a rotation matrix. Divides by the largest component, so no rotation
/// loses precision near a half turn.
fn mat_to_quat(m: &Mat3) -> [f64; 4] {
    let (xx, yy, zz) = (m[0][0], m[1][1], m[2][2]);
    // Four times each squared component.
    let squares = [
        1.0 + xx - yy - zz,
        1.0 - xx + yy - zz,
        1.0 - xx - yy + zz,
        1.0 + xx + yy + zz,
    ];
    let largest = (0..4).fold(0, |best, i| if squares[i] > squares[best] { i } else { best });
    let (xy, xz, yz) = (m[0][1] + m[1][0], m[0][2] + m[2][0], m[1][2] + m[2][1]);
    let (xw, yw, zw) = (m[1][2] - m[2][1], m[2][0] - m[0][2], m[0][1] - m[1][0]);
    let row = match largest {
        0 => [squares[0], xy, xz, xw],
        1 => [xy, squares[1], yz, yw],
        2 => [xz, yz, squares[2], zw],
        _ => [xw, yw, zw, squares[3]],
    };
    normalize_quat(row).unwrap_or([0.0, 0.0, 0.0, 1.0])
}

/// `q` at unit length, or `None` when it is not finite or has no direction.
pub(super) fn normalize_quat(q: [f64; 4]) -> Option<[f64; 4]> {
    let length = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    (length.is_finite() && length > 1.0e-6).then(|| q.map(|v| v / length))
}

fn mul_quat(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let ([ax, ay, az, aw], [bx, by, bz, bw]) = (a, b);
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

/// Eigenvalues and eigenvectors (columns, right handed) of a symmetric matrix by cyclic Jacobi
/// rotations (Golub & Van Loan, *Matrix Computations*, § 8.5).
fn symmetric_eigen(m: &Mat3) -> ([f64; 3], Mat3) {
    let mut a = *m;
    let mut v = IDENTITY;
    for _ in 0..24 {
        let off = a[1][0].abs() + a[2][0].abs() + a[2][1].abs();
        let size = a[0][0].abs() + a[1][1].abs() + a[2][2].abs();
        if off <= size * 1.0e-15 {
            break;
        }
        for (p, q) in [(0, 1), (0, 2), (1, 2)] {
            if a[q][p] == 0.0 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * a[q][p]);
            let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
            let c = 1.0 / (t * t + 1.0).sqrt();
            let s = t * c;
            let mut rotation = IDENTITY;
            rotation[p][p] = c;
            rotation[q][q] = c;
            rotation[q][p] = s;
            rotation[p][q] = -s;
            a = mul(&transpose(&rotation), &mul(&a, &rotation));
            v = mul(&v, &rotation);
        }
    }
    if determinant(&v) < 0.0 {
        v[2] = v[2].map(|x| -x);
    }
    ([a[0][0], a[1][1], a[2][2]], v)
}

/// The real SH basis of the splat asset, bands 0 to 3: orthonormal, orders `-l..=l`, with the
/// Condon–Shortley phase.
fn sh_basis([x, y, z]: [f64; 3]) -> [f64; 16] {
    let (c, s) = (x * x - y * y, 2.0 * x * y);
    let l1 = 0.488_602_511_902_919_9;
    let (l2, l2_mid) = (0.546_274_215_296_039_6, 0.315_391_565_252_520_05);
    let (l3, l3_2) = (0.590_043_589_926_643_5, 1.445_305_721_320_277);
    let (l3_1, l3_0) = (0.457_045_799_464_465_8, 0.373_176_332_590_115_4);
    [
        0.282_094_791_773_878_14,
        -l1 * y,
        l1 * z,
        -l1 * x,
        l2 * s,
        -2.0 * l2 * y * z,
        l2_mid * (3.0 * z * z - 1.0),
        -2.0 * l2 * x * z,
        l2 * c,
        -l3 * (x * s + y * c),
        l3_2 * z * s,
        -l3_1 * (5.0 * z * z - 1.0) * y,
        l3_0 * z * (5.0 * z * z - 3.0),
        -l3_1 * (5.0 * z * z - 1.0) * x,
        l3_2 * z * c,
        -l3 * (x * c - y * s),
    ]
}

/// Coefficient matrices of one orthogonal map for bands 1 to 3, in the leading `2l + 1` rows and
/// columns of each entry.
#[derive(Clone, Debug)]
struct ShRotation([[[f64; 7]; 7]; 3]);

impl ShRotation {
    fn new(q: &Mat3) -> Self {
        // (node, weight) pairs of the four-point Gauss–Legendre rule, exact to degree 7.
        const NODES: [(f64, f64); 4] = [
            (-0.861_136_311_594_052_6, 0.347_854_845_137_453_85),
            (-0.339_981_043_584_856_26, 0.652_145_154_862_546_1),
            (0.339_981_043_584_856_26, 0.652_145_154_862_546_1),
            (0.861_136_311_594_052_6, 0.347_854_845_137_453_85),
        ];
        let inverse = transpose(q);
        let mut bands = [[[0.0; 7]; 7]; 3];
        for (z, weight) in NODES {
            let radius = (1.0 - z * z).sqrt();
            for step in 0..8 {
                let (sin, cos) = (std::f64::consts::FRAC_PI_4 * f64::from(step)).sin_cos();
                let direction = [radius * cos, radius * sin, z];
                let to = sh_basis(direction);
                let from = sh_basis(mul_vec(&inverse, direction));
                let weight = weight * std::f64::consts::FRAC_PI_4;
                for (l, band) in bands.iter_mut().enumerate().map(|(i, band)| (i + 1, band)) {
                    for (i, row) in band.iter_mut().take(2 * l + 1).enumerate() {
                        for (j, cell) in row.iter_mut().take(2 * l + 1).enumerate() {
                            *cell += weight * to[l * l + i] * from[l * l + j];
                        }
                    }
                }
            }
        }
        // Axis swaps and half turns have whole entries: drop the quadrature's rounding.
        for cell in bands.iter_mut().flatten().flatten() {
            let whole = cell.round();
            if (*cell - whole).abs() < 1.0e-12 {
                *cell = whole;
            }
        }
        Self(bands)
    }

    fn apply(&self, sh: &mut [[f32; 3]; 16], degree: u32) {
        for (l, band) in self
            .0
            .iter()
            .enumerate()
            .take(degree as usize)
            .map(|(i, band)| (i + 1, band))
        {
            let mut from = [[0.0; 3]; 7];
            let coefficients = &mut sh[l * l..(l + 1) * (l + 1)];
            for (to, value) in from.iter_mut().zip(coefficients.iter()) {
                *to = value.map(f64::from);
            }
            for (value, row) in coefficients.iter_mut().zip(band) {
                *value = std::array::from_fn(|channel| {
                    row.iter().zip(&from).map(|(m, c)| m * c[channel]).sum::<f64>() as f32
                });
            }
        }
    }
}

/// How the ellipsoid's axes move.
#[derive(Clone, Debug)]
enum Axes {
    /// A rotation and one scale.
    Uniform { rotation: [f64; 4], scale: f64 },
    /// Orthogonal axes with different scales: the ellipsoid needs a new eigenbasis.
    Stretched,
    /// An axis change that may mirror: `linear` is orthogonal.
    AxisChange,
}

/// An affine map for whole splats, with the parts every splat shares computed once.
#[derive(Clone, Debug)]
pub(super) struct SplatTransform {
    linear: Mat3,
    translation: [f64; 3],
    axes: Axes,
    /// `None` when the map leaves directions alone.
    sh: Option<ShRotation>,
}

impl SplatTransform {
    /// The map `x ↦ linear · x + translation` of a scene node.
    ///
    /// # Errors
    /// A reason when the matrix is not finite, collapses an axis, mirrors, or shears: none of them is
    /// a translation, rotation and scale, so the splats' orientation is undefined.
    pub(super) fn from_node(linear: Mat3, translation: [f64; 3]) -> Result<Self, &'static str> {
        if !linear.iter().flatten().chain(&translation).all(|v| v.is_finite()) {
            return Err("its world matrix is not finite");
        }
        let lengths = linear.map(|column| dot(column, column).sqrt());
        if lengths.iter().any(|l| *l < 1.0e-12 || !l.is_finite()) {
            return Err("its world scale is zero on an axis");
        }
        let directions: Mat3 = std::array::from_fn(|c| linear[c].map(|v| v / lengths[c]));
        if [(0, 1), (0, 2), (1, 2)]
            .iter()
            .any(|&(a, b)| dot(directions[a], directions[b]).abs() > AXIS_TOLERANCE)
        {
            return Err("its world matrix shears (a rotated node under a non-uniform scale)");
        }
        if determinant(&directions) < 0.0 {
            return Err("its world matrix mirrors (a negative scale)");
        }
        let longest = lengths.iter().copied().fold(0.0, f64::max);
        let shortest = lengths.iter().copied().fold(f64::INFINITY, f64::min);
        let axes = if longest - shortest <= longest * AXIS_TOLERANCE {
            Axes::Uniform {
                rotation: mat_to_quat(&directions),
                // Exact for equal lengths, so a pure rotation keeps the source scales.
                scale: snap_one((lengths[0] + lengths[1] + lengths[2]) / 3.0),
            }
        } else {
            Axes::Stretched
        };
        Ok(Self {
            linear,
            translation,
            axes,
            sh: (directions != IDENTITY).then(|| ShRotation::new(&directions)),
        })
    }

    /// An axis change: `linear` is a signed permutation, mirrored ones included.
    pub(super) fn from_axes(linear: Mat3) -> Self {
        Self {
            linear,
            translation: [0.0; 3],
            axes: Axes::AxisChange,
            sh: (linear != IDENTITY).then(|| ShRotation::new(&linear)),
        }
    }

    /// Whether applying the map changes nothing.
    pub(super) fn is_identity(&self) -> bool {
        self.linear == IDENTITY && self.translation == [0.0; 3]
    }

    /// Moves one splat whose coefficients stop at `degree`.
    pub(super) fn apply(&self, splat: &mut GaussianSplat, degree: u32) {
        let moved = mul_vec(&self.linear, splat.position.map(f64::from));
        splat.position = std::array::from_fn(|i| (moved[i] + self.translation[i]) as f32);
        let rotation = splat.rotation.map(f64::from);
        match self.axes {
            Axes::Uniform { rotation: by, scale } => {
                splat.rotation = to_unit_f32(mul_quat(by, rotation));
                splat.scale = splat.scale.map(|v| (f64::from(v) * scale) as f32);
            }
            Axes::Stretched => {
                let axes = mul(&self.linear, &quat_to_mat(rotation));
                let mut covariance = [[0.0; 3]; 3];
                for (axis, scale) in axes.iter().zip(splat.scale) {
                    let variance = f64::from(scale) * f64::from(scale);
                    for (c, column) in covariance.iter_mut().enumerate() {
                        for (r, cell) in column.iter_mut().enumerate() {
                            *cell += variance * axis[r] * axis[c];
                        }
                    }
                }
                let (values, vectors) = symmetric_eigen(&covariance);
                splat.rotation = to_unit_f32(mat_to_quat(&vectors));
                splat.scale = values.map(|v| (v.max(0.0).sqrt() as f32).max(MIN_SCALE));
            }
            Axes::AxisChange => {
                // The ellipsoid is symmetric about its mean, so the mirrored frame's opposite spans
                // the same one with a proper rotation.
                let mut axes = mul(&self.linear, &quat_to_mat(rotation));
                if determinant(&axes) < 0.0 {
                    axes = axes.map(|column| column.map(|v| -v));
                }
                splat.rotation = to_unit_f32(mat_to_quat(&axes));
            }
        }
        if let Some(sh) = &self.sh {
            sh.apply(&mut splat.sh, degree);
        }
    }
}

/// One when `v` is one within `f32` rounding, else `v`.
fn snap_one(v: f64) -> f64 {
    if (v - 1.0).abs() < 2.0e-7 { 1.0 } else { v }
}

fn to_unit_f32(q: [f64; 4]) -> [f32; 4] {
    normalize_quat(q)
        .unwrap_or([0.0, 0.0, 0.0, 1.0])
        .map(|v| v as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis_angle(axis: [f64; 3], angle: f64) -> [f64; 4] {
        let length = dot(axis, axis).sqrt();
        let (sin, cos) = (angle / 2.0).sin_cos();
        [
            axis[0] / length * sin,
            axis[1] / length * sin,
            axis[2] / length * sin,
            cos,
        ]
    }

    fn sample() -> GaussianSplat {
        let mut sh = [[0.0; 3]; 16];
        for (i, value) in sh.iter_mut().enumerate() {
            *value = [
                0.3 - 0.07 * i as f32,
                0.05 * i as f32,
                (0.9 * i as f32).sin() * 0.4,
            ];
        }
        GaussianSplat {
            position: [0.5, -1.25, 2.0],
            scale: [0.4, 0.1, 0.02],
            rotation: to_unit_f32(axis_angle([1.0, 2.0, -0.5], 0.8)),
            opacity: 0.7,
            sh,
        }
    }

    fn radiance(splat: &GaussianSplat, d: [f64; 3]) -> [f64; 3] {
        let basis = sh_basis(d);
        std::array::from_fn(|c| splat.sh.iter().zip(basis).map(|(k, b)| f64::from(k[c]) * b).sum())
    }

    fn covariance(splat: &GaussianSplat) -> Mat3 {
        let axes = quat_to_mat(splat.rotation.map(f64::from));
        std::array::from_fn(|c| {
            std::array::from_fn(|r| {
                (0..3)
                    .map(|k| f64::from(splat.scale[k]).powi(2) * axes[k][r] * axes[k][c])
                    .sum()
            })
        })
    }

    fn directions() -> impl Iterator<Item = [f64; 3]> {
        (0..40).map(|i| {
            let z: f64 = -0.95 + 0.0475 * f64::from(i);
            let (sin, cos) = (2.399 * f64::from(i)).sin_cos();
            let radius = (1.0 - z * z).sqrt();
            [radius * cos, radius * sin, z]
        })
    }

    /// The moved splat has covariance `L C Lᵀ` and shows in direction `Q d` what the source showed in `d`.
    fn check(transform: &SplatTransform, q: &Mat3, linear: &Mat3) {
        let source = sample();
        let mut moved = source;
        transform.apply(&mut moved, 3);
        let expected = mul(&mul(linear, &covariance(&source)), &transpose(linear));
        let got = covariance(&moved);
        for (a, b) in got.iter().flatten().zip(expected.iter().flatten()) {
            assert!((a - b).abs() < 1.0e-6, "covariance {got:?} is not {expected:?}");
        }
        for d in directions() {
            let (a, b) = (radiance(&moved, mul_vec(q, d)), radiance(&source, d));
            for (a, b) in a.iter().zip(b) {
                assert!((a - b).abs() < 1.0e-6, "color in {d:?}: {a} is not {b}");
            }
        }
        let unit: f32 = moved.rotation.iter().map(|v| v * v).sum();
        assert!((unit - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn the_basis_is_orthonormal() {
        let identity = ShRotation::new(&IDENTITY);
        for (l, band) in identity.0.iter().enumerate().map(|(i, band)| (i + 1, band)) {
            for (i, row) in band.iter().enumerate() {
                for (j, cell) in row.iter().enumerate() {
                    let expected = if i == j && i < 2 * l + 1 { 1.0 } else { 0.0 };
                    assert_eq!(*cell, expected, "band {l}, entry {i},{j}");
                }
            }
        }
    }

    #[test]
    fn a_rotation_and_a_uniform_scale_move_the_ellipsoid_and_its_color() {
        let q = quat_to_mat(axis_angle([0.3, -1.0, 0.6], 1.9));
        let linear = q.map(|column| column.map(|v| v * 2.5));
        let transform = SplatTransform::from_node(linear, [1.0, 2.0, 3.0]).expect("a similarity");
        assert!(matches!(transform.axes, Axes::Uniform { .. }));
        check(&transform, &q, &linear);
        let mut moved = sample();
        transform.apply(&mut moved, 3);
        let expected = mul_vec(&linear, [0.5, -1.25, 2.0]);
        for (i, value) in moved.position.iter().enumerate() {
            assert!((f64::from(*value) - expected[i] - (i as f64 + 1.0)).abs() < 1.0e-5);
        }
    }

    #[test]
    fn per_axis_scales_give_the_stretched_covariance() {
        let q = quat_to_mat(axis_angle([0.1, 0.4, 1.0], -0.7));
        let scales = [0.5, 3.0, 1.0];
        let linear: Mat3 = std::array::from_fn(|c| q[c].map(|v| v * scales[c]));
        let transform = SplatTransform::from_node(linear, [0.0; 3]).expect("rotation times scale");
        assert!(matches!(transform.axes, Axes::Stretched));
        check(&transform, &q, &linear);
    }

    #[test]
    fn every_signed_axis_permutation_moves_the_ellipsoid_and_its_color() {
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            for signs in 0..8_u32 {
                let mut linear = [[0.0; 3]; 3];
                for (c, r) in order.into_iter().enumerate() {
                    linear[c][r] = if signs >> c & 1 == 0 { 1.0 } else { -1.0 };
                }
                check(&SplatTransform::from_axes(linear), &linear, &linear);
            }
        }
    }

    #[test]
    fn matrices_that_are_no_rotation_and_scale_are_refused() {
        let shear = [[1.0, 0.0, 0.0], [0.5, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let mirror = [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let flat = [[1.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        let broken = [[f64::NAN, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        for (matrix, word) in [
            (shear, "shears"),
            (mirror, "mirrors"),
            (flat, "zero"),
            (broken, "finite"),
        ] {
            let reason = SplatTransform::from_node(matrix, [0.0; 3]).expect_err("not a placement");
            assert!(reason.contains(word), "{reason}");
        }
    }

    #[test]
    fn quaternions_survive_the_matrix_form_at_every_largest_component() {
        for (axis, angle) in [
            ([1.0, 0.1, 0.0], 3.1),
            ([0.1, 1.0, 0.0], 3.1),
            ([0.0, 0.1, 1.0], 3.1),
            ([1.0, 1.0, 1.0], 0.2),
        ] {
            let q = axis_angle(axis, angle);
            let back = mat_to_quat(&quat_to_mat(q));
            let same: f64 = q.iter().zip(back).map(|(a, b)| a * b).sum();
            assert!((same.abs() - 1.0).abs() < 1.0e-12, "{q:?} became {back:?}");
        }
    }
}
