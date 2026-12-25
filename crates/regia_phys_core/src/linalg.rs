// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/math_functions.h, src/math_functions.c and src/math_internal.h, MIT licence.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! The f32 vector, quaternion and matrix types of the solver core.
//!
//! The helpers keep Box3D's order of operations term by term ([`mul_add`]`(a, s, b)` is `a + s * b`, two
//! roundings, never fused), so a Strict step gives the same bits on every IEEE target. The square root is
//! [`PinnedLibm`]'s IEEE root with a canonical NaN ([`sqrt`]); nothing here calls a transcendental.
//!
//! Matrices are column-major (`cx`, `cy`, `cz`), like Box3D's `b3Matrix3`.

use crate::det_math::{DetMath, PinnedLibm};
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetStateError, DetWriter};
use core::ops::{Add, AddAssign, Mul, Neg, Sub, SubAssign};

/// The correctly rounded IEEE square root with a canonical NaN: [`PinnedLibm`]'s [`DetMath::sqrt`].
/// Strict and Fast use this same root without passing a provider through the solver.
#[inline]
pub fn sqrt(x: f32) -> f32 {
    DetMath::sqrt(&PinnedLibm, x)
}

/// The IEEE 754 `remainder(x, y)`: `x - n * y` with `n` the integer nearest `x / y` (ties to even), computed
/// exactly with integer arithmetic, so every host gives the same bits without a library call.
///
/// The result is exact (it is always representable) and its magnitude is at most `|y| / 2`. A NaN operand, an
/// infinite `x` or a zero `y` gives the canonical NaN; an infinite `y` gives `x`; a zero result keeps the sign
/// of `x`.
#[must_use]
pub fn remainder(x: f32, y: f32) -> f32 {
    const SIGN: u32 = 0x8000_0000;
    let nan = f32::from_bits(crate::float::CANONICAL_NAN_BITS);
    if x.is_nan() || y.is_nan() || x.is_infinite() || y == 0.0 {
        return nan;
    }
    if y.is_infinite() || x == 0.0 {
        return x;
    }
    let sign = x.to_bits() & SIGN;
    let ax = f32::from_bits(x.to_bits() & !SIGN);
    let ay = f32::from_bits(y.to_bits() & !SIGN);
    if ax < ay {
        // The quotient rounds to 0 (even) or to 1. `ax - ay` is exact here: ay / 2 < ax < ay.
        let twice = ax + ax;
        let magnitude = if twice > ay { ax - ay } else { ax };
        return f32::from_bits(magnitude.to_bits() ^ sign);
    }
    let (mx, ex) = mantissa_exponent(ax);
    let (my, ey) = mantissa_exponent(ay);
    // `ax >= ay` puts `ex >= ey`: shift the dividend one bit at a time, keeping the running remainder and the
    // quotient's last bit.
    let my = u64::from(my);
    let mut r = u64::from(mx) % my;
    let mut odd = (u64::from(mx) / my) & 1 == 1;
    for _ in 0..(ex - ey) {
        r <<= 1;
        if r >= my {
            r -= my;
            odd = true;
        } else {
            odd = false;
        }
    }
    // `r` counts units of 2^ey. Round the quotient to nearest, ties to even.
    let (m, negative) = if 2 * r > my || (2 * r == my && odd) {
        (my - r, true)
    } else {
        (r, false)
    };
    // `m < 2^24`, so `m as f32` is exact, and so is the product by the power of two (the value is a
    // representable multiple of 2^ey with ey >= -149).
    let magnitude = (m as f32) * pow2(ey);
    let result_sign = if negative { sign ^ SIGN } else { sign };
    f32::from_bits(magnitude.to_bits() | result_sign)
}

/// A finite positive `v` as `m * 2^e` with an integer `m < 2^24`.
fn mantissa_exponent(v: f32) -> (u32, i32) {
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 0 {
        (frac, -149)
    } else {
        (frac | 0x0080_0000, exp - 150)
    }
}

/// `2^e` for `-149 <= e <= 127`, built from bits.
fn pow2(e: i32) -> f32 {
    if e >= -126 {
        f32::from_bits(((e + 127) as u32) << 23)
    } else {
        f32::from_bits(1u32 << (e + 149))
    }
}

/// `1000 * f32::MIN_POSITIVE`: the length-squared floor under which Box3D treats a vector as zero.
pub const TINY_SQ: f32 = 1000.0 * f32::MIN_POSITIVE;

/// A 3D vector.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    /// X component.
    pub x: f32,
    /// Y component (up in the default gravity).
    pub y: f32,
    /// Z component.
    pub z: f32,
}

impl Vec3 {
    /// The zero vector.
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0);
    /// `(1, 0, 0)`.
    pub const X: Self = Self::new(1.0, 0.0, 0.0);
    /// `(0, 1, 0)`.
    pub const Y: Self = Self::new(0.0, 1.0, 0.0);
    /// `(0, 0, 1)`.
    pub const Z: Self = Self::new(0.0, 0.0, 1.0);

    /// A vector from components.
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    /// The components as an array.
    #[inline]
    pub const fn to_array(self) -> [f32; 3] {
        [self.x, self.y, self.z]
    }

    /// Component by index (0, 1 or 2; any larger index reads `z`).
    #[inline]
    pub fn get(self, i: usize) -> f32 {
        match i {
            0 => self.x,
            1 => self.y,
            _ => self.z,
        }
    }

    /// `s * self`, component-wise.
    pub fn scale(self, s: f32) -> Self {
        Self::new(s * self.x, s * self.y, s * self.z)
    }

    /// Dot product, `x*x' + y*y' + z*z'` left to right.
    pub fn dot(self, b: Self) -> f32 {
        self.x * b.x + self.y * b.y + self.z * b.z
    }

    /// Cross product.
    pub fn cross(self, b: Self) -> Self {
        Self::new(
            self.y * b.z - self.z * b.y,
            self.z * b.x - self.x * b.z,
            self.x * b.y - self.y * b.x,
        )
    }

    /// Squared length.
    pub fn length_squared(self) -> f32 {
        self.x * self.x + self.y * self.y + self.z * self.z
    }

    /// Length (IEEE square root).
    pub fn length(self) -> f32 {
        sqrt(self.length_squared())
    }

    /// Distance to `b`.
    pub fn distance(self, b: Self) -> f32 {
        (b - self).length()
    }

    /// Unit vector, or zero when the squared length is at most [`TINY_SQ`].
    pub fn normalize(self) -> Self {
        let l2 = self.length_squared();
        if l2 > TINY_SQ {
            let s = 1.0 / sqrt(l2);
            return Self::new(s * self.x, s * self.y, s * self.z);
        }
        Self::ZERO
    }

    /// `(length, unit)`, both zero when the squared length is at most [`TINY_SQ`].
    pub fn length_and_normalize(self) -> (f32, Self) {
        let l2 = self.length_squared();
        if l2 > TINY_SQ {
            let l = sqrt(l2);
            let s = 1.0 / l;
            return (l, Self::new(s * self.x, s * self.y, s * self.z));
        }
        (0.0, Self::ZERO)
    }

    /// A unit vector perpendicular to a unit `self`.
    pub fn perp(self) -> Self {
        let p = if self.x < -0.5 || 0.5 < self.x {
            Self::new(self.y, -self.x, 0.0)
        } else {
            Self::new(0.0, self.z, -self.y)
        };
        p.normalize()
    }

    /// Component-wise absolute value.
    pub fn abs(self) -> Self {
        Self::new(self.x.abs(), self.y.abs(), self.z.abs())
    }

    /// Component-wise deterministic minimum.
    pub fn min(self, b: Self) -> Self {
        Self::new(det_min(self.x, b.x), det_min(self.y, b.y), det_min(self.z, b.z))
    }

    /// Component-wise deterministic maximum.
    pub fn max(self, b: Self) -> Self {
        Self::new(det_max(self.x, b.x), det_max(self.y, b.y), det_max(self.z, b.z))
    }

    /// Box3D's `b3Blend2`: `s * a + t * b`.
    pub fn blend2(s: f32, a: Self, t: f32, b: Self) -> Self {
        Self::new(s * a.x + t * b.x, s * a.y + t * b.y, s * a.z + t * b.z)
    }

    /// Whether every component is finite.
    /// Box3D's `b3Lerp`: `(1 - alpha) a + alpha b`, per component.
    pub fn lerp(a: Self, b: Self, alpha: f32) -> Self {
        let k = 1.0 - alpha;
        Self::new(
            k * a.x + alpha * b.x,
            k * a.y + alpha * b.y,
            k * a.z + alpha * b.z,
        )
    }

    /// Box3D's `b3ModifiedCross`: the cross product with every minus sign turned to a plus. With
    /// `abs` inputs it bounds how far a rotation moves the corners of an extent box.
    pub fn modified_cross(a: Self, b: Self) -> Self {
        Self::new(
            a.y * b.z + a.z * b.y,
            a.z * b.x + a.x * b.z,
            a.x * b.y + a.y * b.x,
        )
    }

    /// Whether every component is finite.
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        let Self { x, y, z } = self;
        w.f32(x);
        w.f32(y);
        w.f32(z);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self::new(r.f32()?, r.f32()?, r.f32()?))
    }
}

impl Add for Vec3 {
    type Output = Self;
    fn add(self, b: Self) -> Self {
        Self::new(self.x + b.x, self.y + b.y, self.z + b.z)
    }
}

impl Sub for Vec3 {
    type Output = Self;
    fn sub(self, b: Self) -> Self {
        Self::new(self.x - b.x, self.y - b.y, self.z - b.z)
    }
}

impl Neg for Vec3 {
    type Output = Self;
    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}

impl Mul<Vec3> for f32 {
    type Output = Vec3;
    fn mul(self, v: Vec3) -> Vec3 {
        v.scale(self)
    }
}

impl AddAssign for Vec3 {
    fn add_assign(&mut self, b: Self) {
        *self = *self + b;
    }
}

impl SubAssign for Vec3 {
    fn sub_assign(&mut self, b: Self) {
        *self = *self - b;
    }
}

impl StateHash for Vec3 {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { x, y, z } = *self;
        mix.f32(x);
        mix.f32(y);
        mix.f32(z);
    }
}

/// A 2D vector (the friction tangent plane).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec2 {
    /// Along the first tangent.
    pub x: f32,
    /// Along the second tangent.
    pub y: f32,
}

impl Vec2 {
    /// A vector from components.
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    /// Dot product.
    pub fn dot(self, b: Self) -> f32 {
        self.x * b.x + self.y * b.y
    }
}

impl StateHash for Vec2 {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.x);
        mix.f32(self.y);
    }
}

/// A 2x2 column-major matrix.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Matrix2 {
    /// First column.
    pub cx: Vec2,
    /// Second column.
    pub cy: Vec2,
}

impl Matrix2 {
    /// Box3D's `b3Invert2`: the inverse, or zero when the determinant is at most [`TINY_SQ`] in magnitude.
    pub fn inverse(self) -> Self {
        let det = self.cx.x * self.cy.y - self.cx.y * self.cy.x;
        if det.abs() > TINY_SQ {
            let inv = 1.0 / det;
            return Self {
                cx: Vec2::new(inv * self.cy.y, -inv * self.cx.y),
                cy: Vec2::new(-inv * self.cy.x, inv * self.cx.x),
            };
        }
        Self::default()
    }

    /// Box3D's `b3MulMV2`: `self * v`.
    pub fn mul_v(self, v: Vec2) -> Vec2 {
        Vec2::new(
            self.cx.x * v.x + self.cy.x * v.y,
            self.cx.y * v.x + self.cy.y * v.y,
        )
    }
}

/// A 3x3 column-major matrix.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mat3 {
    /// First column.
    pub cx: Vec3,
    /// Second column.
    pub cy: Vec3,
    /// Third column.
    pub cz: Vec3,
}

impl Mat3 {
    /// The zero matrix.
    pub const ZERO: Self = Self {
        cx: Vec3::ZERO,
        cy: Vec3::ZERO,
        cz: Vec3::ZERO,
    };
    /// The identity.
    pub const IDENTITY: Self = Self {
        cx: Vec3::X,
        cy: Vec3::Y,
        cz: Vec3::Z,
    };

    /// A diagonal matrix.
    pub const fn diagonal(x: f32, y: f32, z: f32) -> Self {
        Self {
            cx: Vec3::new(x, 0.0, 0.0),
            cy: Vec3::new(0.0, y, 0.0),
            cz: Vec3::new(0.0, 0.0, z),
        }
    }

    /// `self * v`.
    pub fn mul_v(self, v: Vec3) -> Vec3 {
        Vec3::new(
            self.cx.x * v.x + self.cy.x * v.y + self.cz.x * v.z,
            self.cx.y * v.x + self.cy.y * v.y + self.cz.y * v.z,
            self.cx.z * v.x + self.cy.z * v.y + self.cz.z * v.z,
        )
    }

    /// `self * b`.
    pub fn mul_m(self, b: Self) -> Self {
        Self {
            cx: self.mul_v(b.cx),
            cy: self.mul_v(b.cy),
            cz: self.mul_v(b.cz),
        }
    }

    /// The transpose.
    pub fn transpose(self) -> Self {
        Self {
            cx: Vec3::new(self.cx.x, self.cy.x, self.cz.x),
            cy: Vec3::new(self.cx.y, self.cy.y, self.cz.y),
            cz: Vec3::new(self.cx.z, self.cy.z, self.cz.z),
        }
    }

    /// Component-wise sum.
    pub fn add_m(self, b: Self) -> Self {
        Self {
            cx: self.cx + b.cx,
            cy: self.cy + b.cy,
            cz: self.cz + b.cz,
        }
    }

    /// `s * self`.
    pub fn scale(self, s: f32) -> Self {
        Self {
            cx: self.cx.scale(s),
            cy: self.cy.scale(s),
            cz: self.cz.scale(s),
        }
    }

    /// The determinant, `cx . (cy x cz)`.
    pub fn determinant(self) -> f32 {
        self.cx.dot(self.cy.cross(self.cz))
    }

    /// Box3D's `b3InvertMatrix`: the inverse from the column cross products, or zero when the
    /// determinant is at most [`TINY_SQ`] in magnitude.
    pub fn inverse(self) -> Self {
        let det = self.determinant();
        if det.abs() > TINY_SQ {
            let inv = 1.0 / det;
            let r0 = self.cy.cross(self.cz).scale(inv);
            let r1 = self.cz.cross(self.cx).scale(inv);
            let r2 = self.cx.cross(self.cy).scale(inv);
            return Self {
                cx: r0,
                cy: r1,
                cz: r2,
            }
            .transpose();
        }
        Self::ZERO
    }

    /// Box3D's `b3Solve3`: `x` with `self * x = b`, or zero when the determinant is at most [`TINY_SQ`]
    /// Box3D's `b3InvertT`: the cofactor rows scaled by `1/det` without the final transpose. Equal to
    /// the inverse for a symmetric matrix (an inertia tensor). Zero when `|det|` is at most [`TINY_SQ`].
    pub fn inverse_t(self) -> Self {
        let det = self.determinant();
        if det.abs() > TINY_SQ {
            let inv = 1.0 / det;
            return Self {
                cx: self.cy.cross(self.cz).scale(inv),
                cy: self.cz.cross(self.cx).scale(inv),
                cz: self.cx.cross(self.cy).scale(inv),
            };
        }
        Self::ZERO
    }

    /// in magnitude.
    pub fn solve(self, b: Vec3) -> Vec3 {
        let det = self.determinant();
        if det.abs() > TINY_SQ {
            let inv = 1.0 / det;
            let sx = self.cy.cross(self.cz);
            let sy = self.cz.cross(self.cx);
            let sz = self.cx.cross(self.cy);
            return Vec3::new(inv * sx.dot(b), inv * sy.dot(b), inv * sz.dot(b));
        }
        Vec3::ZERO
    }

    /// `(R * self) * Rᵀ` for a rotation matrix `R`: an inertia tensor from local to world axes, in the
    /// operation order of Box3D's world inverse-inertia update
    /// (`b3MulMM(b3MulMM(R, invInertiaLocal), b3Transpose(R))` in `solver.c` and `body.c`). The other
    /// association, `R * (self * Rᵀ)` (Box3D's `b3RotateInertia`, see `narrow::hull`), rounds
    /// differently.
    pub fn rotate_tensor(self, r: Self) -> Self {
        r.mul_m(self).mul_m(r.transpose())
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        let Self { cx, cy, cz } = self;
        cx.save(w);
        cy.save(w);
        cz.save(w);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            cx: Vec3::load(r)?,
            cy: Vec3::load(r)?,
            cz: Vec3::load(r)?,
        })
    }
}

impl StateHash for Mat3 {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { cx, cy, cz } = *self;
        cx.hash_into(mix);
        cy.hash_into(mix);
        cz.hash_into(mix);
    }
}

/// A rotation quaternion, vector part `v` and scalar `s`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quaternion {
    /// Vector part.
    pub v: Vec3,
    /// Scalar part.
    pub s: f32,
}

impl Default for Quaternion {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Quaternion {
    /// No rotation.
    pub const IDENTITY: Self = Self {
        v: Vec3::ZERO,
        s: 1.0,
    };

    /// A quaternion from parts (not normalized).
    pub const fn new(v: Vec3, s: f32) -> Self {
        Self { v, s }
    }

    /// The rotation of `angle` radians around the unit `axis`, from a precomputed `(cos, sin)` of the
    /// half angle (the caller takes them from its `DetMath` provider).
    pub fn from_axis_half_cos_sin(axis: Vec3, half_cos: f32, half_sin: f32) -> Self {
        Self {
            v: axis.scale(half_sin),
            s: half_cos,
        }
    }

    /// The rotation of `radians` about the unit `axis`, with the half-angle sine and cosine from
    /// `math` (the caller's provider, so Strict and Fast agree with the rest of the step).
    pub fn from_axis_angle(axis: Vec3, radians: f32, math: &impl DetMath) -> Self {
        // det-scan: allow(std_float_fn): DetMath::sin_cos on the caller's provider, not f32::sin_cos.
        let (s, c) = math.sin_cos(0.5 * radians);
        Self::from_axis_half_cos_sin(axis, c, s)
    }

    /// Box3D's `b3RotateVector`: `v + 2 (q.v x (q.v x v + s v))`.
    pub fn rotate(self, v: Vec3) -> Vec3 {
        let t1 = self.v.cross(v);
        let t2 = mul_add(t1, self.s, v);
        let t3 = self.v.cross(t2);
        mul_add(v, 2.0, t3)
    }

    /// Box3D's `b3InvRotateVector`: `v + 2 (q.v x (q.v x v - s v))`.
    pub fn inv_rotate(self, v: Vec3) -> Vec3 {
        let t1 = self.v.cross(v);
        let t2 = mul_sub(t1, self.s, v);
        let t3 = self.v.cross(t2);
        mul_add(v, 2.0, t3)
    }

    /// Box3D's `b3MulQuat`: `self * b`.
    pub fn mul_quat(self, b: Self) -> Self {
        let v = self.v.cross(b.v) + b.v.scale(self.s) + self.v.scale(b.s);
        let s = self.s * b.s - self.v.dot(b.v);
        Self { v, s }
    }

    /// The conjugate (the inverse of a unit quaternion).
    pub fn conjugate(self) -> Self {
        Self {
            v: -self.v,
            s: self.s,
        }
    }

    /// Box3D's `b3DotQuat`: quaternion dot product.
    pub fn dot(self, b: Self) -> f32 {
        self.v.x * b.v.x + self.v.y * b.v.y + self.v.z * b.v.z + self.s * b.s
    }

    /// Box3D's `b3InvMulQuat`: `conj(self) * b`, written in Box3D's cross/mul-add/mul-sub form. Negation
    /// is exact in IEEE arithmetic, so this gives the same bits as `self.conjugate().mul_quat(b)`.
    pub fn inv_mul(self, b: Self) -> Self {
        let t1 = b.v.cross(self.v);
        let t2 = mul_add(t1, self.s, b.v);
        let t3 = mul_sub(t2, b.s, self.v);
        Self {
            v: t3,
            s: self.s * b.s + self.v.dot(b.v),
        }
    }

    /// Box3D's `b3NormalizeQuat`: unit length, or identity when the squared length is at most
    /// [`TINY_SQ`].
    pub fn normalize(self) -> Self {
        let l2 = self.v.length_squared() + self.s * self.s;
        if l2 > TINY_SQ {
            let k = 1.0 / sqrt(l2);
            return Self {
                v: Vec3::new(k * self.v.x, k * self.v.y, k * self.v.z),
                s: k * self.s,
            };
        }
        Self::IDENTITY
    }

    /// Box3D's `b3IntegrateRotation`: `normalize(q + 0.5 (dr, 0) q)`.
    pub fn integrate(self, delta_rotation: Vec3) -> Self {
        let qd = Self {
            v: delta_rotation.scale(0.5),
            s: 0.0,
        }
        .mul_quat(self);
        Self {
            v: self.v + qd.v,
            s: qd.s + self.s,
        }
        .normalize()
    }

    /// Box3D's `b3MakeMatrixFromQuat`.
    pub fn to_matrix(self) -> Mat3 {
        let q = self.v;
        let xx = q.x * q.x;
        let yy = q.y * q.y;
        let zz = q.z * q.z;
        let xy = q.x * q.y;
        let xz = q.x * q.z;
        let xw = q.x * self.s;
        let yz = q.y * q.z;
        let yw = q.y * self.s;
        let zw = q.z * self.s;
        Mat3 {
            cx: Vec3::new(1.0 - 2.0 * (yy + zz), 2.0 * (xy + zw), 2.0 * (xz - yw)),
            cy: Vec3::new(2.0 * (xy - zw), 1.0 - 2.0 * (xx + zz), 2.0 * (yz + xw)),
            cz: Vec3::new(2.0 * (xz + yw), 2.0 * (yz - xw), 1.0 - 2.0 * (xx + yy)),
        }
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        let Self { v, s } = self;
        v.save(w);
        w.f32(s);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            v: Vec3::load(r)?,
            s: r.f32()?,
        })
    }
}

impl StateHash for Quaternion {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { v, s } = *self;
        v.hash_into(mix);
        mix.f32(s);
    }
}

/// A rigid transform: rotate by `q`, then translate by `p`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transform {
    /// Translation.
    pub p: Vec3,
    /// Rotation.
    pub q: Quaternion,
}

impl Transform {
    /// No motion.
    pub const IDENTITY: Self = Self {
        p: Vec3::ZERO,
        q: Quaternion::IDENTITY,
    };

    /// A transform from parts.
    pub const fn new(p: Vec3, q: Quaternion) -> Self {
        Self { p, q }
    }

    /// A pure translation.
    pub const fn from_translation(p: Vec3) -> Self {
        Self {
            p,
            q: Quaternion::IDENTITY,
        }
    }

    /// `q v + p`.
    pub fn apply(self, v: Vec3) -> Vec3 {
        self.q.rotate(v) + self.p
    }

    /// `q⁻¹ (v - p)`.
    pub fn inv_apply(self, v: Vec3) -> Vec3 {
        self.q.inv_rotate(v - self.p)
    }

    /// Box3D's `b3InvMulWorldTransforms`: `self⁻¹ * b` (B's frame in A's frame).
    pub fn inv_mul(self, b: Self) -> Self {
        Self {
            p: self.q.inv_rotate(b.p - self.p),
            q: self.q.inv_mul(b.q),
        }
    }

    /// Compose two transforms: `self * b` (transform `b` from `self`'s local frame into world space).
    pub fn mul_transform(self, b: Self) -> Self {
        Self {
            p: self.apply(b.p),
            q: self.q.mul_quat(b.q).normalize(),
        }
    }
}

impl StateHash for Transform {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { p, q } = *self;
        p.hash_into(mix);
        q.hash_into(mix);
    }
}

/// An axis-aligned bounding box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Aabb {
    /// Lower corner.
    pub lower: Vec3,
    /// Upper corner.
    pub upper: Vec3,
}

impl Aabb {
    /// Whether the boxes overlap (touching counts).
    pub fn overlaps(self, b: Self) -> bool {
        !(b.lower.x > self.upper.x
            || b.lower.y > self.upper.y
            || b.lower.z > self.upper.z
            || self.lower.x > b.upper.x
            || self.lower.y > b.upper.y
            || self.lower.z > b.upper.z)
    }

    /// Whether `b` lies inside `self`.
    pub fn contains(self, b: Self) -> bool {
        self.lower.x <= b.lower.x
            && self.lower.y <= b.lower.y
            && self.lower.z <= b.lower.z
            && b.upper.x <= self.upper.x
            && b.upper.y <= self.upper.y
            && b.upper.z <= self.upper.z
    }

    /// The smallest box holding both boxes.
    pub fn union(self, b: Self) -> Self {
        Self {
            lower: self.lower.min(b.lower),
            upper: self.upper.max(b.upper),
        }
    }

    /// Grown by `m` on every side.
    pub fn inflate(self, m: f32) -> Self {
        let d = Vec3::new(m, m, m);
        Self {
            lower: self.lower - d,
            upper: self.upper + d,
        }
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        let Self { lower, upper } = self;
        lower.save(w);
        upper.save(w);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            lower: Vec3::load(r)?,
            upper: Vec3::load(r)?,
        })
    }
}

impl StateHash for Aabb {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { lower, upper } = *self;
        lower.hash_into(mix);
        upper.hash_into(mix);
    }
}

/// Box3D's `b3Steiner`: the parallel-axis term for a point `mass` at `origin` (add it to move an
/// inertia tensor from the centre of mass to the origin).
pub fn steiner(mass: f32, origin: Vec3) -> Mat3 {
    let ixx = mass * (origin.y * origin.y + origin.z * origin.z);
    let iyy = mass * (origin.x * origin.x + origin.z * origin.z);
    let izz = mass * (origin.x * origin.x + origin.y * origin.y);
    let ixy = -mass * origin.x * origin.y;
    let ixz = -mass * origin.x * origin.z;
    let iyz = -mass * origin.y * origin.z;
    Mat3 {
        cx: Vec3::new(ixx, ixy, ixz),
        cy: Vec3::new(ixy, iyy, iyz),
        cz: Vec3::new(ixz, iyz, izz),
    }
}

/// Box3D's `b3ComputeQuatBetweenUnitVectors`: the shortest rotation taking unit `v1` to unit `v2`
/// (a perpendicular half-turn when they are anti-parallel).
pub fn quat_between_unit_vectors(v1: Vec3, v2: Vec3) -> Quaternion {
    let m = Vec3::lerp(v1, v2, 0.5);
    let tolerance = 100.0 * f32::EPSILON;
    let out = if m.length_squared() > tolerance * tolerance {
        Quaternion::new(v1.cross(m), v1.dot(m))
    } else if v1.x.abs() > 0.5 {
        Quaternion::new(Vec3::new(v1.y, -v1.x, 0.0), 0.0)
    } else {
        Quaternion::new(Vec3::new(0.0, v1.z, -v1.y), 0.0)
    };
    out.normalize()
}

/// Box3D's `b3MulAdd(a, s, b)`: `a + s * b`, two roundings.
#[inline]
pub fn mul_add(a: Vec3, s: f32, b: Vec3) -> Vec3 {
    Vec3::new(a.x + s * b.x, a.y + s * b.y, a.z + s * b.z)
}

/// Box3D's `b3MulSub(a, s, b)`: `a - s * b`, two roundings.
#[inline]
pub fn mul_sub(a: Vec3, s: f32, b: Vec3) -> Vec3 {
    Vec3::new(a.x - s * b.x, a.y - s * b.y, a.z - s * b.z)
}

/// Box3D's `b3ClampFloat` on the deterministic clamp.
pub fn clamp(x: f32, lo: f32, hi: f32) -> f32 {
    det_clamp(x, lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_round_trips() {
        let q = Quaternion::new(Vec3::new(0.1, 0.2, -0.3), 0.9).normalize();
        let v = Vec3::new(1.0, -2.0, 0.5);
        let back = q.inv_rotate(q.rotate(v));
        assert!((back - v).length() < 1e-5);
        let m = q.to_matrix();
        assert!((m.mul_v(v) - q.rotate(v)).length() < 1e-5);
    }

    #[test]
    fn inverse_and_solve_agree() {
        let m = Mat3 {
            cx: Vec3::new(4.0, 1.0, 0.0),
            cy: Vec3::new(1.0, 3.0, 0.5),
            cz: Vec3::new(0.0, 0.5, 2.0),
        };
        let b = Vec3::new(1.0, 2.0, 3.0);
        let x1 = m.inverse().mul_v(b);
        let x2 = m.solve(b);
        assert!((x1 - x2).length() < 1e-5);
        assert!((m.mul_v(x2) - b).length() < 1e-5);
        let k = Matrix2 {
            cx: Vec2::new(2.0, 1.0),
            cy: Vec2::new(1.0, 3.0),
        };
        let r = k.inverse().mul_v(k.mul_v(Vec2::new(0.5, -1.0)));
        assert!((r.x - 0.5).abs() < 1e-6 && (r.y + 1.0).abs() < 1e-6);
    }

    #[test]
    fn perp_is_perpendicular_and_unit() {
        for v in [Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(0.6, 0.0, 0.8)] {
            let p = v.perp();
            assert!(p.dot(v).abs() < 1e-6);
            assert!((p.length() - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn quat_dot_and_inv_mul_match_identity() {
        let a = Quaternion::new(Vec3::new(0.1, -0.2, 0.3), 0.9).normalize();
        let b = Quaternion::new(Vec3::new(-0.3, 0.4, 0.1), 0.8).normalize();
        assert!((a.dot(a) - 1.0).abs() < 1e-6);
        let rel = a.inv_mul(b);
        let back = a.mul_quat(rel);
        assert!((back.v - b.v).length() < 1e-6);
        assert!((back.s - b.s).abs() < 1e-6);
    }

    fn v3_bits(b: [u32; 3]) -> Vec3 {
        Vec3::new(f32::from_bits(b[0]), f32::from_bits(b[1]), f32::from_bits(b[2]))
    }

    fn m3_bits(b: [[u32; 3]; 3]) -> Mat3 {
        Mat3 {
            cx: v3_bits(b[0]),
            cy: v3_bits(b[1]),
            cz: v3_bits(b[2]),
        }
    }

    fn m3_to_bits(m: Mat3) -> [[u32; 3]; 3] {
        [m.cx, m.cy, m.cz].map(|c| [c.x.to_bits(), c.y.to_bits(), c.z.to_bits()])
    }

    /// Box3D's world inverse-inertia update is `b3MulMM(b3MulMM(R, I), b3Transpose(R))`. The expected
    /// bits come from that expression in Box3D's C math header (x86-64 SSE, no contraction); the other
    /// association `R * (I * Rᵀ)` differs in four elements for this input.
    #[test]
    fn rotate_tensor_matches_box3d_world_inertia_bits() {
        let r = m3_bits([
            [0xbf29_2032, 0x3e72_f67a, 0xbf36_53a3],
            [0xbeb6_5445, 0xbf6f_2ae4, 0x3c9c_6454],
            [0xbf29_2dc9, 0x3e88_509a, 0x3f33_a2d0],
        ]);
        let i = m3_bits([
            [0x3f0e_af1d, 0x3cc2_9bb3, 0xbdb7_856b],
            [0x3cc2_9bb3, 0x4000_ca9f, 0x3d7e_b31d],
            [0xbdb7_856b, 0x3d7e_b31d, 0x40cd_e749],
        ]);
        let box3d = [
            [0x4051_5498, 0xbef3_355c, 0xc02f_c674],
            [0xbef3_355e, 0x400c_3b60, 0x3f86_57fa],
            [0xc02f_c675, 0x3f86_57fa, 0x4062_b501],
        ];
        assert_eq!(m3_to_bits(i.rotate_tensor(r)), box3d);
        assert_ne!(m3_to_bits(r.mul_m(i.mul_m(r.transpose()))), box3d);
    }

    /// `inv_mul` against `b3InvMulQuat` bits from Box3D's C math header, and bit equality with
    /// `conjugate().mul_quat` over a sweep (negation is exact, so the two forms cannot differ).
    #[test]
    fn inv_mul_matches_box3d_bits_and_conjugate_form() {
        let q = |b: [u32; 4]| Quaternion::new(v3_bits([b[0], b[1], b[2]]), f32::from_bits(b[3]));
        let bits = |q: Quaternion| [q.v.x.to_bits(), q.v.y.to_bits(), q.v.z.to_bits(), q.s.to_bits()];
        let q1 = q([0xbf30_8402, 0xbf31_ef38, 0x3d7e_22b8, 0x3e46_9b06]);
        let q2 = q([0x3f39_5da1, 0xbf2f_32af, 0xbbed_ddd1, 0x3dae_dc29]);
        assert_eq!(
            bits(q1.inv_mul(q2)),
            [0x3e1b_71c6, 0xbde8_0eca, 0xbf7b_5b94, 0xbbf5_3af8]
        );
        let mut seed = 0x9e37_79b9_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / 8_388_608.0 - 1.0
        };
        for _ in 0..4096 {
            let a = Quaternion::new(Vec3::new(next(), next(), next()), next()).normalize();
            let b = Quaternion::new(Vec3::new(next(), next(), next()), next()).normalize();
            assert_eq!(bits(a.inv_mul(b)), bits(a.conjugate().mul_quat(b)));
        }
    }
}
#[cfg(test)]
mod remainder_tests {
    use super::remainder;

    fn check(x: f32, y: f32) {
        let got = remainder(x, y);
        let want = libm::remainderf(x, y);
        if want.is_nan() {
            assert!(got.is_nan(), "remainder({x:e}, {y:e}) = {got:e}, want NaN");
            assert_eq!(got.to_bits(), crate::float::CANONICAL_NAN_BITS);
        } else {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "remainder({x:e}, {y:e}) = {got:e}, want {want:e}"
            );
        }
    }

    #[test]
    fn edge_cases_match_ieee() {
        let two_pi = 2.0 * crate::constants::PI;
        let specials = [
            0.0f32,
            -0.0,
            1.0,
            -1.0,
            0.5,
            1.5,
            2.5,
            -2.5,
            3.0,
            two_pi,
            -two_pi,
            0.5 * two_pi,
            -0.5 * two_pi,
            f32::MIN_POSITIVE,
            1.0e-45,
            3.0e-45,
            f32::MAX,
            -f32::MAX,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            1.0e30,
            7.0,
            100.0,
        ];
        for &x in &specials {
            for &y in &specials {
                check(x, y);
            }
        }
    }

    #[test]
    fn random_values_match_ieee() {
        // A fixed xorshift stream over raw bit patterns (finite values only) and over angle-sized values.
        let mut s: u32 = 0x9e37_79b9;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            s
        };
        let two_pi = 2.0 * crate::constants::PI;
        for _ in 0..200_000 {
            let x = f32::from_bits(next());
            let y = f32::from_bits(next());
            if x.is_finite() && y.is_finite() {
                check(x, y);
            }
            let a = (next() as f32 / u32::MAX as f32 - 0.5) * 40.0;
            check(a, two_pi);
        }
    }
}
