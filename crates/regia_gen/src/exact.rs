// SPDX-License-Identifier: MPL-2.0
//! Exact geometric predicates (`orient2d`, `orient3d`) and canonical arbitrary-precision
//! rationals (`BigInt`, `BigRat`) for robust 2D/3D geometry in `regia_gen` (ADR-16564, KI-WD-042).
//!
//! Method:
//! - Fast floating-point error-bound filters from J. R. Shewchuk, "Adaptive Precision
//!   Floating-Point Arithmetic and Fast Robust Geometric Predicates", Discrete & Computational
//!   Geometry 18(3), 1997, pp. 305–363.
//! - Exact dyadic integer (`BigInt`) fallback whenever a fast filter is inconclusive or
//!   non-finite, guaranteeing exact signs for every finite IEEE 754 `f64` input without overflow,
//!   underflow, or FMA.
//! - Canonical GCD-reduced `BigRat` (`den > 0`, `gcd(|num|, den) == 1`) with exact round-to-even
//!   conversion back to `f64` and `f32`, so intersection coordinates computed on different sides
//!   of a seam produce identical keys and deterministic bits on every platform.

use std::cmp::Ordering;
use std::ops::{Add, Div, Mul, Neg, Sub};

/// Arbitrary-precision signed integer stored in little-endian base-`2^64` limbs.
///
/// Invariants:
/// - `sign` is `-1`, `0`, or `1`.
/// - `sign == 0` iff `limbs.is_empty()`.
/// - The most significant limb is non-zero whenever `limbs` is non-empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BigInt {
    sign: i8,
    limbs: Vec<u64>,
}

impl BigInt {
    pub(crate) fn zero() -> Self {
        Self {
            sign: 0,
            limbs: Vec::new(),
        }
    }

    pub(crate) fn one() -> Self {
        Self {
            sign: 1,
            limbs: vec![1],
        }
    }

    pub(crate) fn from_i64(v: i64) -> Self {
        if v == 0 {
            Self::zero()
        } else if v > 0 {
            Self {
                sign: 1,
                limbs: vec![v as u64],
            }
        } else {
            Self {
                sign: -1,
                limbs: vec![v.unsigned_abs()],
            }
        }
    }

    pub(crate) fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            Self {
                sign: 1,
                limbs: vec![v],
            }
        }
    }

    pub(crate) fn from_i128(v: i128) -> Self {
        if v == 0 {
            return Self::zero();
        }
        let sign = if v > 0 { 1 } else { -1 };
        let mag = v.unsigned_abs();
        let lo = mag as u64;
        let hi = (mag >> 64) as u64;
        let limbs = if hi == 0 { vec![lo] } else { vec![lo, hi] };
        Self { sign, limbs }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.sign == 0
    }

    pub(crate) fn is_one(&self) -> bool {
        self.sign == 1 && self.limbs.len() == 1 && self.limbs[0] == 1
    }

    pub(crate) fn signum(&self) -> i8 {
        self.sign
    }

    pub(crate) fn abs(&self) -> Self {
        Self {
            sign: if self.sign == 0 { 0 } else { 1 },
            limbs: self.limbs.clone(),
        }
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.limbs.is_empty() {
            self.sign = 0;
        }
    }

    pub(crate) fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize),
        }
    }

    pub(crate) fn trailing_zeros(&self) -> usize {
        for (i, &w) in self.limbs.iter().enumerate() {
            if w != 0 {
                return i * 64 + w.trailing_zeros() as usize;
            }
        }
        0
    }

    pub(crate) fn to_u128_abs(&self) -> Option<u128> {
        match self.limbs.as_slice() {
            [] => Some(0),
            [lo] => Some(u128::from(*lo)),
            [lo, hi] => Some(u128::from(*lo) | (u128::from(*hi) << 64)),
            _ => None,
        }
    }

    pub(crate) fn shl(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let word_shift = bits / 64;
        let bit_shift = bits % 64;
        let mut out = vec![0u64; word_shift + self.limbs.len() + usize::from(bit_shift != 0)];
        if bit_shift == 0 {
            out[word_shift..word_shift + self.limbs.len()].copy_from_slice(&self.limbs);
        } else {
            let mut carry = 0u64;
            for (i, &w) in self.limbs.iter().enumerate() {
                out[word_shift + i] = (w << bit_shift) | carry;
                carry = w >> (64 - bit_shift);
            }
            out[word_shift + self.limbs.len()] = carry;
        }
        let mut res = Self {
            sign: self.sign,
            limbs: out,
        };
        res.normalize();
        res
    }

    pub(crate) fn shr_abs(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.abs();
        }
        let word_shift = bits / 64;
        if word_shift >= self.limbs.len() {
            return Self::zero();
        }
        let bit_shift = bits % 64;
        let mut out = vec![0u64; self.limbs.len() - word_shift];
        if bit_shift == 0 {
            out.copy_from_slice(&self.limbs[word_shift..]);
        } else {
            for (i, slot) in out.iter_mut().enumerate() {
                let lo = self.limbs[word_shift + i] >> bit_shift;
                let hi = if word_shift + i + 1 < self.limbs.len() {
                    self.limbs[word_shift + i + 1] << (64 - bit_shift)
                } else {
                    0
                };
                *slot = lo | hi;
            }
        }
        let mut res = Self { sign: 1, limbs: out };
        res.normalize();
        res
    }

    fn cmp_mag(a: &[u64], b: &[u64]) -> Ordering {
        match a.len().cmp(&b.len()) {
            Ordering::Equal => {
                for i in (0..a.len()).rev() {
                    match a[i].cmp(&b[i]) {
                        Ordering::Equal => {}
                        ord => return ord,
                    }
                }
                Ordering::Equal
            }
            ord => ord,
        }
    }

    fn add_mag(a: &[u64], b: &[u64]) -> Vec<u64> {
        let n = a.len().max(b.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u128;
        for i in 0..n {
            let av = u128::from(a.get(i).copied().unwrap_or(0));
            let bv = u128::from(b.get(i).copied().unwrap_or(0));
            let sum = av + bv + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        out
    }

    /// Requires `|a| >= |b|`.
    fn sub_mag(a: &[u64], b: &[u64]) -> Vec<u64> {
        let mut out = Vec::with_capacity(a.len());
        let mut borrow = 0i128;
        for (i, &a_limb) in a.iter().enumerate() {
            let av = i128::from(a_limb);
            let bv = i128::from(b.get(i).copied().unwrap_or(0));
            let mut diff = av - bv - borrow;
            if diff < 0 {
                diff += 1i128 << 64;
                borrow = 1;
            } else {
                borrow = 0;
            }
            out.push(diff as u64);
        }
        while out.last() == Some(&0) {
            out.pop();
        }
        out
    }

    fn mul_mag(a: &[u64], b: &[u64]) -> Vec<u64> {
        if a.is_empty() || b.is_empty() {
            return Vec::new();
        }
        let mut out = vec![0u64; a.len() + b.len()];
        for (i, &av) in a.iter().enumerate() {
            if av == 0 {
                continue;
            }
            let mut carry = 0u128;
            let av = u128::from(av);
            for (j, &bv) in b.iter().enumerate() {
                let prod = av * u128::from(bv) + u128::from(out[i + j]) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + b.len()] = carry as u64;
        }
        while out.last() == Some(&0) {
            out.pop();
        }
        out
    }

    /// Divides `|self|` by `|other|` (non-zero), returning `(quotient, remainder)` with non-negative
    /// signs.
    pub(crate) fn div_rem_abs(&self, other: &Self) -> (Self, Self) {
        debug_assert!(!other.is_zero(), "division by zero in BigInt");
        if self.is_zero() {
            return (Self::zero(), Self::zero());
        }
        if let (Some(a), Some(b)) = (self.to_u128_abs(), other.to_u128_abs()) {
            let q = a / b;
            let r = a % b;
            return (Self::from_i128(q as i128), Self::from_i128(r as i128));
        }
        match Self::cmp_mag(&self.limbs, &other.limbs) {
            Ordering::Less => return (Self::zero(), self.abs()),
            Ordering::Equal => return (Self::one(), Self::zero()),
            Ordering::Greater => {}
        }
        // Single-limb divisor fast path.
        if other.limbs.len() == 1 {
            let d = u128::from(other.limbs[0]);
            let mut q = vec![0u64; self.limbs.len()];
            let mut rem = 0u128;
            for i in (0..self.limbs.len()).rev() {
                let cur = (rem << 64) | u128::from(self.limbs[i]);
                q[i] = (cur / d) as u64;
                rem = cur % d;
            }
            let mut q_int = Self { sign: 1, limbs: q };
            q_int.normalize();
            return (q_int, Self::from_u64(rem as u64));
        }
        // Multi-limb binary long division using word-shifted comparisons.
        let mut rem = self.abs();
        let shift_top = self.bit_len() - other.bit_len();
        let mut q_limbs = vec![0u64; shift_top / 64 + 1];
        let mut shifted = other.abs().shl(shift_top);
        for bit in (0..=shift_top).rev() {
            if Self::cmp_mag(&rem.limbs, &shifted.limbs) != Ordering::Less {
                rem.limbs = Self::sub_mag(&rem.limbs, &shifted.limbs);
                rem.normalize();
                q_limbs[bit / 64] |= 1u64 << (bit % 64);
            }
            if bit > 0 {
                // Shift `shifted` right by 1 bit in place.
                let mut carry = 0u64;
                for w in shifted.limbs.iter_mut().rev() {
                    let next_carry = (*w & 1) << 63;
                    *w = (*w >> 1) | carry;
                    carry = next_carry;
                }
                shifted.normalize();
            }
        }
        let mut q = Self {
            sign: 1,
            limbs: q_limbs,
        };
        q.normalize();
        (q, rem)
    }

    /// Stein's binary GCD of `|a|` and `|b|`.
    pub(crate) fn gcd(a: &Self, b: &Self) -> Self {
        if a.is_zero() {
            return b.abs();
        }
        if b.is_zero() {
            return a.abs();
        }
        if let (Some(mut u), Some(mut v)) = (a.to_u128_abs(), b.to_u128_abs()) {
            let shift = (u | v).trailing_zeros();
            u >>= u.trailing_zeros();
            while v != 0 {
                v >>= v.trailing_zeros();
                if u > v {
                    std::mem::swap(&mut u, &mut v);
                }
                v -= u;
            }
            return Self::from_i128((u << shift) as i128);
        }
        let mut u = a.abs();
        let mut v = b.abs();
        let tz_u = u.trailing_zeros();
        let tz_v = v.trailing_zeros();
        let shift = tz_u.min(tz_v);
        if tz_u > 0 {
            u = u.shr_abs(tz_u);
        }
        if tz_v > 0 {
            v = v.shr_abs(tz_v);
        }
        while !v.is_zero() {
            let tz = v.trailing_zeros();
            if tz > 0 {
                v = v.shr_abs(tz);
            }
            if Self::cmp_mag(&u.limbs, &v.limbs) == Ordering::Greater {
                std::mem::swap(&mut u, &mut v);
            }
            v.limbs = Self::sub_mag(&v.limbs, &u.limbs);
            v.normalize();
        }
        u.shl(shift)
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.sign.cmp(&other.sign) {
            Ordering::Equal => match self.sign {
                0 => Ordering::Equal,
                1 => Self::cmp_mag(&self.limbs, &other.limbs),
                _ => Self::cmp_mag(&other.limbs, &self.limbs),
            },
            ord => ord,
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for &BigInt {
    type Output = BigInt;
    fn neg(self) -> BigInt {
        BigInt {
            sign: -self.sign,
            limbs: self.limbs.clone(),
        }
    }
}

impl Neg for BigInt {
    type Output = BigInt;
    fn neg(mut self) -> BigInt {
        self.sign = -self.sign;
        self
    }
}

impl Add for &BigInt {
    type Output = BigInt;
    fn add(self, rhs: &BigInt) -> BigInt {
        if self.is_zero() {
            return rhs.clone();
        }
        if rhs.is_zero() {
            return self.clone();
        }
        if self.sign == rhs.sign {
            return BigInt {
                sign: self.sign,
                limbs: BigInt::add_mag(&self.limbs, &rhs.limbs),
            };
        }
        match BigInt::cmp_mag(&self.limbs, &rhs.limbs) {
            Ordering::Equal => BigInt::zero(),
            Ordering::Greater => BigInt {
                sign: self.sign,
                limbs: BigInt::sub_mag(&self.limbs, &rhs.limbs),
            },
            Ordering::Less => BigInt {
                sign: rhs.sign,
                limbs: BigInt::sub_mag(&rhs.limbs, &self.limbs),
            },
        }
    }
}

impl Sub for &BigInt {
    type Output = BigInt;
    fn sub(self, rhs: &BigInt) -> BigInt {
        if rhs.is_zero() {
            return self.clone();
        }
        let neg_rhs = -rhs;
        self + &neg_rhs
    }
}

impl Mul for &BigInt {
    type Output = BigInt;
    fn mul(self, rhs: &BigInt) -> BigInt {
        if self.is_zero() || rhs.is_zero() {
            return BigInt::zero();
        }
        let limbs = BigInt::mul_mag(&self.limbs, &rhs.limbs);
        if limbs.is_empty() {
            BigInt::zero()
        } else {
            BigInt {
                sign: self.sign * rhs.sign,
                limbs,
            }
        }
    }
}

/// Canonical exact rational `num / den` (`den > 0`, `gcd(|num|, den) == 1`; zero is `0 / 1`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BigRat {
    num: BigInt,
    den: BigInt,
}

impl BigRat {
    pub(crate) fn zero() -> Self {
        Self {
            num: BigInt::zero(),
            den: BigInt::one(),
        }
    }

    pub(crate) fn one() -> Self {
        Self {
            num: BigInt::one(),
            den: BigInt::one(),
        }
    }

    pub(crate) fn from_i64(v: i64) -> Self {
        Self {
            num: BigInt::from_i64(v),
            den: BigInt::one(),
        }
    }

    pub(crate) fn new(mut num: BigInt, mut den: BigInt) -> Self {
        debug_assert!(!den.is_zero(), "BigRat denominator must be non-zero");
        if num.is_zero() {
            return Self::zero();
        }
        if den.signum() < 0 {
            num = -num;
            den = -den;
        }
        if den.is_one() {
            return Self { num, den };
        }
        let g = BigInt::gcd(&num, &den);
        if g.is_one() {
            Self { num, den }
        } else {
            let sign = num.signum();
            let (mut qn, _) = num.div_rem_abs(&g);
            qn.sign = sign;
            let (qd, _) = den.div_rem_abs(&g);
            Self { num: qn, den: qd }
        }
    }

    /// Exact rational value of a finite `f64` (`(-1)^s * mant * 2^exp`), already in lowest terms.
    pub(crate) fn from_f64(v: f64) -> Self {
        debug_assert!(v.is_finite(), "BigRat::from_f64 requires finite input");
        if v == 0.0 {
            return Self::zero();
        }
        let (sign, mant, exp) = decode_f64(v);
        let tz = mant.trailing_zeros();
        let odd_mant = mant >> tz;
        let exp = exp + tz as i32;
        let mut num = BigInt::from_u64(odd_mant);
        num.sign = sign;
        if exp >= 0 {
            Self {
                num: num.shl(exp as usize),
                den: BigInt::one(),
            }
        } else {
            Self {
                num,
                den: BigInt::one().shl((-exp) as usize),
            }
        }
    }

    /// Exact rational value of a finite `f32`.
    pub(crate) fn from_f32(v: f32) -> Self {
        Self::from_f64(f64::from(v))
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub(crate) fn signum(&self) -> i8 {
        self.num.signum()
    }

    pub(crate) fn abs(&self) -> Self {
        Self {
            num: self.num.abs(),
            den: self.den.clone(),
        }
    }

    /// Exact round-to-nearest-even conversion to `f64`.
    pub(crate) fn to_f64(&self) -> f64 {
        if self.is_zero() {
            return 0.0;
        }
        let neg = self.num.signum() < 0;
        let num_abs = self.num.abs();
        let den = &self.den;
        // Estimate floor(log2(|num| / den)).
        let mut exp = num_abs.bit_len() as i32 - den.bit_len() as i32;
        // Shift so scaled_num / scaled_den lies in [2^52, 2^53).
        // We compare num_abs * 2^(52 - exp) against den.
        let mut target_shift = 52 - exp;
        let (mut q, mut r, used_den) = shift_div(&num_abs, den, target_shift);
        // Adjust if quotient landed outside [2^52, 2^53).
        if q.bit_len() > 53 {
            exp += 1;
            target_shift -= 1;
            let res = shift_div(&num_abs, den, target_shift);
            q = res.0;
            r = res.1;
            return finish_f64(neg, exp, q, r, &res.2);
        } else if q.bit_len() < 53 {
            exp -= 1;
            target_shift += 1;
            let res = shift_div(&num_abs, den, target_shift);
            q = res.0;
            r = res.1;
            return finish_f64(neg, exp, q, r, &res.2);
        }
        finish_f64(neg, exp, q, r, &used_den)
    }

    /// Exact round-to-nearest-even conversion to `f32`.
    pub(crate) fn to_f32(&self) -> f32 {
        if self.is_zero() {
            return 0.0;
        }
        let neg = self.num.signum() < 0;
        let num_abs = self.num.abs();
        let den = &self.den;
        let mut exp = num_abs.bit_len() as i32 - den.bit_len() as i32;
        let mut target_shift = 23 - exp;
        let (mut q, mut r, used_den) = shift_div(&num_abs, den, target_shift);
        if q.bit_len() > 24 {
            exp += 1;
            target_shift -= 1;
            let res = shift_div(&num_abs, den, target_shift);
            q = res.0;
            r = res.1;
            return finish_f32(neg, exp, q, r, &res.2);
        } else if q.bit_len() < 24 {
            exp -= 1;
            target_shift += 1;
            let res = shift_div(&num_abs, den, target_shift);
            q = res.0;
            r = res.1;
            return finish_f32(neg, exp, q, r, &res.2);
        }
        finish_f32(neg, exp, q, r, &used_den)
    }
}

fn shift_div(num: &BigInt, den: &BigInt, shift: i32) -> (BigInt, BigInt, BigInt) {
    if shift >= 0 {
        let snum = num.shl(shift as usize);
        let (q, r) = snum.div_rem_abs(den);
        (q, r, den.clone())
    } else {
        let sden = den.shl((-shift) as usize);
        let (q, r) = num.div_rem_abs(&sden);
        (q, r, sden)
    }
}

fn finish_f64(neg: bool, mut exp: i32, q: BigInt, r: BigInt, den: &BigInt) -> f64 {
    let mut mant = q.to_u128_abs().unwrap_or(0) as u64;
    // Round to nearest even: compare 2*r vs den.
    let twice_r = r.shl(1);
    let round_up = match twice_r.cmp(den) {
        Ordering::Greater => true,
        Ordering::Equal => (mant & 1) == 1,
        Ordering::Less => false,
    };
    if round_up {
        mant += 1;
        if mant == (1u64 << 53) {
            mant >>= 1;
            exp += 1;
        }
    }
    if exp > 1023 {
        return if neg { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    if exp < -1022 {
        // Subnormal or underflow to zero.
        let shift = (-1022 - exp) as u32;
        let bits = if shift >= 53 {
            0u64
        } else {
            // Simple subnormal rounding from exact mantissa.
            let half = 1u64 << (shift - 1);
            let rem_bits = mant & ((1u64 << shift) - 1);
            let mut sub = mant >> shift;
            if rem_bits > half || (rem_bits == half && (sub & 1) == 1) {
                sub += 1;
            }
            sub
        };
        let sign_bit = if neg { 1u64 << 63 } else { 0 };
        return f64::from_bits(sign_bit | bits);
    }
    let exp_bits = ((exp + 1023) as u64) << 52;
    let frac_bits = mant & ((1u64 << 52) - 1);
    let sign_bit = if neg { 1u64 << 63 } else { 0 };
    f64::from_bits(sign_bit | exp_bits | frac_bits)
}

fn finish_f32(neg: bool, mut exp: i32, q: BigInt, r: BigInt, den: &BigInt) -> f32 {
    let mut mant = q.to_u128_abs().unwrap_or(0) as u32;
    let twice_r = r.shl(1);
    let round_up = match twice_r.cmp(den) {
        Ordering::Greater => true,
        Ordering::Equal => (mant & 1) == 1,
        Ordering::Less => false,
    };
    if round_up {
        mant += 1;
        if mant == (1u32 << 24) {
            mant >>= 1;
            exp += 1;
        }
    }
    if exp > 127 {
        return if neg { f32::NEG_INFINITY } else { f32::INFINITY };
    }
    if exp < -126 {
        let shift = (-126 - exp) as u32;
        let bits = if shift >= 24 {
            0u32
        } else {
            let half = 1u32 << (shift - 1);
            let rem_bits = mant & ((1u32 << shift) - 1);
            let mut sub = mant >> shift;
            if rem_bits > half || (rem_bits == half && (sub & 1) == 1) {
                sub += 1;
            }
            sub
        };
        let sign_bit = if neg { 1u32 << 31 } else { 0 };
        return f32::from_bits(sign_bit | bits);
    }
    let exp_bits = ((exp + 127) as u32) << 23;
    let frac_bits = mant & ((1u32 << 23) - 1);
    let sign_bit = if neg { 1u32 << 31 } else { 0 };
    f32::from_bits(sign_bit | exp_bits | frac_bits)
}

impl Ord for BigRat {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.num.signum().cmp(&other.num.signum()) {
            Ordering::Equal => {
                if self.num.is_zero() {
                    Ordering::Equal
                } else if self.den == other.den {
                    self.num.cmp(&other.num)
                } else {
                    (&self.num * &other.den).cmp(&(&other.num * &self.den))
                }
            }
            ord => ord,
        }
    }
}

impl PartialOrd for BigRat {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for &BigRat {
    type Output = BigRat;
    fn neg(self) -> BigRat {
        BigRat {
            num: -&self.num,
            den: self.den.clone(),
        }
    }
}

impl Neg for BigRat {
    type Output = BigRat;
    fn neg(mut self) -> BigRat {
        self.num = -self.num;
        self
    }
}

impl Add for &BigRat {
    type Output = BigRat;
    fn add(self, rhs: &BigRat) -> BigRat {
        if self.is_zero() {
            return rhs.clone();
        }
        if rhs.is_zero() {
            return self.clone();
        }
        if self.den == rhs.den {
            return BigRat::new(&self.num + &rhs.num, self.den.clone());
        }
        let num = &(&self.num * &rhs.den) + &(&rhs.num * &self.den);
        let den = &self.den * &rhs.den;
        BigRat::new(num, den)
    }
}

impl Sub for &BigRat {
    type Output = BigRat;
    fn sub(self, rhs: &BigRat) -> BigRat {
        if rhs.is_zero() {
            return self.clone();
        }
        if self.is_zero() {
            return -rhs;
        }
        if self.den == rhs.den {
            return BigRat::new(&self.num - &rhs.num, self.den.clone());
        }
        let num = &(&self.num * &rhs.den) - &(&rhs.num * &self.den);
        let den = &self.den * &rhs.den;
        BigRat::new(num, den)
    }
}

impl Mul for &BigRat {
    type Output = BigRat;
    fn mul(self, rhs: &BigRat) -> BigRat {
        if self.is_zero() || rhs.is_zero() {
            return BigRat::zero();
        }
        BigRat::new(&self.num * &rhs.num, &self.den * &rhs.den)
    }
}

impl Div for &BigRat {
    type Output = BigRat;
    fn div(self, rhs: &BigRat) -> BigRat {
        debug_assert!(!rhs.is_zero(), "BigRat division by zero");
        if self.is_zero() {
            return BigRat::zero();
        }
        BigRat::new(&self.num * &rhs.den, &self.den * &rhs.num)
    }
}

/// Decodes a non-zero finite `f64` into `(sign, mantissa, exponent)` such that
/// `v = sign * mantissa * 2^exponent`.
fn decode_f64(v: f64) -> (i8, u64, i32) {
    let bits = v.to_bits();
    let sign = if bits >> 63 == 1 { -1 } else { 1 };
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp_bits == 0 {
        (sign, frac, -1074)
    } else {
        (sign, (1u64 << 52) | frac, exp_bits - 1075)
    }
}

/// Scales a slice of finite `f64` values onto a common power-of-two integer grid (`min_exp`),
/// returning exact `BigInt` values whose ratios and determinant signs equal the original `f64`s.
fn scale_f64s_to_bigint<const N: usize>(vals: [f64; N]) -> [BigInt; N] {
    let mut decoded = [(0i8, 0u64, 0i32); N];
    let mut min_exp = i32::MAX;
    for (i, &v) in vals.iter().enumerate() {
        if v != 0.0 {
            let (s, m, e) = decode_f64(v);
            let tz = m.trailing_zeros();
            let e = e + tz as i32;
            decoded[i] = (s, m >> tz, e);
            if e < min_exp {
                min_exp = e;
            }
        }
    }
    if min_exp == i32::MAX {
        return std::array::from_fn(|_| BigInt::zero());
    }
    std::array::from_fn(|i| {
        let (s, m, e) = decoded[i];
        if s == 0 {
            BigInt::zero()
        } else {
            let mut b = BigInt::from_u64(m);
            b.sign = s;
            b.shl((e - min_exp) as usize)
        }
    })
}

/// Exact sign (`-1`, `0`, `+1`) of the 2D orientation determinant
/// `(a[0] - c[0]) * (b[1] - c[1]) - (a[1] - c[1]) * (b[0] - c[0])`
/// (equivalent to `(b - a) × (c - a)`: `+1` when `a → b → c` is counter-clockwise).
pub(crate) fn orient2d_sign(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> i8 {
    let det_left = (a[0] - c[0]) * (b[1] - c[1]);
    let det_right = (a[1] - c[1]) * (b[0] - c[0]);
    let det = det_left - det_right;
    if det.is_finite() {
        let det_sum = if det_left > 0.0 {
            if det_right <= 0.0 {
                return if det > 0.0 {
                    1
                } else if det < 0.0 {
                    -1
                } else {
                    0
                };
            }
            det_left + det_right
        } else if det_left < 0.0 {
            if det_right >= 0.0 {
                return if det > 0.0 {
                    1
                } else if det < 0.0 {
                    -1
                } else {
                    0
                };
            }
            -det_left - det_right
        } else {
            return if det > 0.0 {
                1
            } else if det < 0.0 {
                -1
            } else {
                0
            };
        };
        // Shewchuk's exact stage-A bound: (3 + 16*eps) * eps.
        const ERRBOUND_A: f64 = 3.330_669_073_875_471_6e-16;
        let bound = ERRBOUND_A * det_sum;
        if det >= bound {
            return 1;
        }
        if -det >= bound {
            return -1;
        }
    }
    orient2d_exact_bigint(a, b, c)
}

fn orient2d_exact_bigint(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> i8 {
    let [ax, ay, bx, by, cx, cy] = scale_f64s_to_bigint([a[0], a[1], b[0], b[1], c[0], c[1]]);
    let acx = &ax - &cx;
    let acy = &ay - &cy;
    let bcx = &bx - &cx;
    let bcy = &by - &cy;
    let det = &(&acx * &bcy) - &(&acy * &bcx);
    det.signum()
}

/// Exact sign (`-1`, `0`, `+1`) of `dot((b - a) × (c - a), d - a)`:
/// `+1` when `d` lies strictly on the front (CCW normal) side of triangle `(a, b, c)`,
/// `0` when coplanar, `-1` on the back side.
pub(crate) fn orient3d_sign(a: [f64; 3], b: [f64; 3], c: [f64; 3], d: [f64; 3]) -> i8 {
    let ba_x = b[0] - a[0];
    let ba_y = b[1] - a[1];
    let ba_z = b[2] - a[2];
    let ca_x = c[0] - a[0];
    let ca_y = c[1] - a[1];
    let ca_z = c[2] - a[2];
    let da_x = d[0] - a[0];
    let da_y = d[1] - a[1];
    let da_z = d[2] - a[2];

    let bc_yz = ba_y * ca_z;
    let bc_zy = ba_z * ca_y;
    let bc_zx = ba_z * ca_x;
    let bc_xz = ba_x * ca_z;
    let bc_xy = ba_x * ca_y;
    let bc_yx = ba_y * ca_x;

    let det = da_x * (bc_yz - bc_zy) + da_y * (bc_zx - bc_xz) + da_z * (bc_xy - bc_yx);
    if det.is_finite() {
        let permanent = (bc_yz.abs() + bc_zy.abs()) * da_x.abs()
            + (bc_zx.abs() + bc_xz.abs()) * da_y.abs()
            + (bc_xy.abs() + bc_yx.abs()) * da_z.abs();
        // Shewchuk's exact stage-A bound: (7 + 56*eps) * eps.
        const ERRBOUND_A: f64 = 7.771_561_172_376_103e-16;
        let bound = ERRBOUND_A * permanent;
        if det > bound {
            return 1;
        }
        if -det > bound {
            return -1;
        }
    }
    orient3d_exact_bigint(a, b, c, d)
}

fn orient3d_exact_bigint(a: [f64; 3], b: [f64; 3], c: [f64; 3], d: [f64; 3]) -> i8 {
    let [ax, ay, az, bx, by, bz, cx, cy, cz, dx, dy, dz] = scale_f64s_to_bigint([
        a[0], a[1], a[2], b[0], b[1], b[2], c[0], c[1], c[2], d[0], d[1], d[2],
    ]);
    let ba_x = &bx - &ax;
    let ba_y = &by - &ay;
    let ba_z = &bz - &az;
    let ca_x = &cx - &ax;
    let ca_y = &cy - &ay;
    let ca_z = &cz - &az;
    let da_x = &dx - &ax;
    let da_y = &dy - &ay;
    let da_z = &dz - &az;

    let nx = &(&ba_y * &ca_z) - &(&ba_z * &ca_y);
    let ny = &(&ba_z * &ca_x) - &(&ba_x * &ca_z);
    let nz = &(&ba_x * &ca_y) - &(&ba_y * &ca_x);
    let det = &(&(&nx * &da_x) + &(&ny * &da_y)) + &(&nz * &da_z);
    det.signum()
}

/// Exact 2D orientation sign on rational points: `(b - a) × (c - a)`.
pub(crate) fn orient2d_rat(a: &[BigRat; 2], b: &[BigRat; 2], c: &[BigRat; 2]) -> i8 {
    let abx = &b[0] - &a[0];
    let aby = &b[1] - &a[1];
    let acx = &c[0] - &a[0];
    let acy = &c[1] - &a[1];
    (&(&abx * &acy) - &(&aby * &acx)).signum()
}

/// Exact 3D cross product of rational vectors.
pub(crate) fn cross3_rat(a: &[BigRat; 3], b: &[BigRat; 3]) -> [BigRat; 3] {
    [
        &(&a[1] * &b[2]) - &(&a[2] * &b[1]),
        &(&a[2] * &b[0]) - &(&a[0] * &b[2]),
        &(&a[0] * &b[1]) - &(&a[1] * &b[0]),
    ]
}

/// Exact 3D dot product of rational vectors.
pub(crate) fn dot3_rat(a: &[BigRat; 3], b: &[BigRat; 3]) -> BigRat {
    &(&(&a[0] * &b[0]) + &(&a[1] * &b[1])) + &(&a[2] * &b[2])
}

/// Exact 3D vector subtraction.
pub(crate) fn sub3_rat(a: &[BigRat; 3], b: &[BigRat; 3]) -> [BigRat; 3] {
    [&a[0] - &b[0], &a[1] - &b[1], &a[2] - &b[2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bigint_arithmetic_and_gcd() {
        let a = BigInt::from_i128(1_000_000_000_000_000_000_000_000i128);
        let b = BigInt::from_i128(-333_333_333_333_333_333_333_333i128);
        let prod = &a * &b;
        let (q, r) = prod.div_rem_abs(&a);
        assert_eq!(q, b.abs());
        assert!(r.is_zero());
        let g = BigInt::gcd(&BigInt::from_i64(48), &BigInt::from_i64(-18));
        assert_eq!(g, BigInt::from_i64(6));
    }

    #[test]
    fn bigrat_roundtrip_and_canonical_equality() {
        for v in [0.0f32, -0.0, 1.0, -1.0, 0.1, 1e-7, 1e7, 0.7, std::f32::consts::PI] {
            let r = BigRat::from_f32(v);
            assert_eq!(r.to_f32(), v + 0.0, "f32 roundtrip failed for {v}");
            assert_eq!(r.to_f64(), f64::from(v) + 0.0, "f64 roundtrip failed for {v}");
        }
        let a = BigRat::new(BigInt::from_i64(6), BigInt::from_i64(9));
        let b = BigRat::new(BigInt::from_i64(-2), BigInt::from_i64(-3));
        assert_eq!(a, b);
    }

    #[test]
    fn orient2d_and_orient3d_exact_on_nearly_collinear_points() {
        // Points displaced by 1 ULP near 1e6 where naive f64 cross product cancels to 0.
        let a = [0.0, 0.0];
        let b = [1.0e6, 1.0e6];
        let c_above = [1.0e6 + 1.0, 1.0e6 + 1.0 + f64::EPSILON * 1.0e6];
        let c_on = [2.0e6, 2.0e6];
        assert_eq!(orient2d_sign(a, b, c_on), 0);
        assert_eq!(orient2d_sign(a, b, c_above), 1);
        assert_eq!(orient2d_sign(a, c_above, b), -1);

        let p0 = [0.0, 0.0, 0.0];
        let p1 = [1.0e5, 0.0, 0.0];
        let p2 = [0.0, 1.0e5, 0.0];
        assert_eq!(orient3d_sign(p0, p1, p2, [0.5, 0.5, 0.0]), 0);
        assert_eq!(orient3d_sign(p0, p1, p2, [0.5, 0.5, 1e-30]), 1);
        assert_eq!(orient3d_sign(p0, p1, p2, [0.5, 0.5, -1e-30]), -1);
    }
}
