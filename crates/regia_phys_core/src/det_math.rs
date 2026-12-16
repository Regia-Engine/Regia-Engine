// SPDX-License-Identifier: MPL-2.0
//! The physics mode and the pluggable deterministic math (ADR-14144).
//!
//! [`Mode::Strict`] is the lockstep contract: f32, no fused multiply-add, ordered iteration, one
//! thread, and every transcendental through a [`DetMath`] provider. Cross-target NaN bit identity
//! depends on the provider: [`LibmBare`] retains bare libm NaN results for compatibility.
//! [`Mode::Fast`] runs the same solver code wide and threaded; it is deterministic on one binary but
//! not across targets.
//!
//! Three providers ship:
//!
//! - [`PinnedLibm`] (Regia's default): [`crate::math`], the exactly pinned pure-Rust libm
//!   (ADR-8012 A-4, ADR-8013) with the canonical correctly rounded `atan2`, every NaN result folded
//!   to the canonical NaN; its bits are versioned by [`crate::PINNED_LIBM_BITS_VERSION`]. A sim
//!   whose goldens were recorded on `regia_detsim::math` keeps its bits with it (state hashes fold
//!   NaNs canonically already).
//! - [`LibmBare`] (`math-bits version 0`, ADR-14321): bare pinned `libm` 0.2.16 everywhere, with
//!   `atan2` applying [`crate::float::canon_zero`] to its inputs and
//!   [`crate::float::canonical_f32_bits`] to its output; every other method passes `libm`'s NaN
//!   result through untouched.
//! - [`PortableTrig`]: [`crate::portable`], built only from `+ - * /`, comparisons, `floor` and the
//!   IEEE square root; no libm at all for its core trigonometry and exponential.
//!
//! For [`PinnedLibm`] and [`PortableTrig`], the square root is IEEE with canonical NaN
//! ([`crate::math::sqrt`] and [`crate::math::sqrt_f64`]); [`LibmBare`] overrides both to pass bare
//! `libm` NaN bits through untouched.

use crate::fpu::{self, FpEnvReport};
use crate::{float, math, portable};

/// How a physics world steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// Lockstep and prediction: bit-identical on every supported target given the same inputs and the
    /// same [`DetMath`] provider, subject to its NaN contract ([`LibmBare`] retains host NaN bits).
    /// f32 state, no `mul_add`, no std transcendentals, entity-id order, single-threaded step,
    /// the IEEE default floating-point environment.
    Strict,
    /// Single-player and presentation: the same solver code, SIMD-wide and multi-threaded, with a
    /// result that is independent of the thread count but may differ between targets.
    Fast,
}

impl Mode {
    /// `true` for [`Mode::Strict`].
    #[must_use]
    pub const fn is_strict(self) -> bool {
        matches!(self, Self::Strict)
    }

    /// `true` when two targets (x86-64 and aarch64, any OS) step to the same bits: only
    /// [`Mode::Strict`] promises that, subject to the selected provider's NaN contract. This
    /// mode-only query does not inspect the provider; [`LibmBare`] can return host-dependent NaNs.
    #[must_use]
    pub const fn bit_identical_across_targets(self) -> bool {
        self.is_strict()
    }

    /// The floating-point guard a step runs first. In [`Mode::Strict`] it puts the calling thread's
    /// floating-point environment back to the IEEE default (round to nearest, no flush-to-zero, no
    /// denormals-are-zero) through [`fpu::ensure_default_fp_env`] and returns what it found, so a
    /// host can log foreign code that changed it. In [`Mode::Fast`] it leaves the environment alone
    /// and returns `None`.
    pub fn enter_step(self) -> Option<FpEnvReport> {
        match self {
            Self::Strict => Some(fpu::ensure_default_fp_env()),
            Self::Fast => None,
        }
    }
}

/// The transcendentals a deterministic step may call.
///
/// A provider is a zero-sized value picked once per world; the methods take `&self` so a world can
/// hold either a concrete provider (monomorphized, no call overhead) or a `&dyn DetMath`. Every
/// method is a pure function of its arguments within the provider's documented target contract.
/// [`PinnedLibm`] and [`PortableTrig`] canonicalize NaN results; [`LibmBare`] preserves bare libm
/// NaN results, whose sign and payload can differ across targets.
pub trait DetMath {
    /// A short stable name for logs and replay headers (`"pinned-libm"`, `"libm-bare"`,
    /// `"portable-trig"`).
    fn name(&self) -> &'static str;
    /// `sin(x)`.
    fn sin(&self, x: f32) -> f32;
    /// `cos(x)`.
    fn cos(&self, x: f32) -> f32;
    /// `(sin(x), cos(x))`. Each provider defines it so it never disagrees with [`DetMath::sin`] and
    /// [`DetMath::cos`] called alone.
    fn sin_cos(&self, x: f32) -> (f32, f32);
    /// `atan2(y, x)` in `[-π, π]`.
    fn atan2(&self, y: f32, x: f32) -> f32;
    /// `acos(x)` in `[0, π]`.
    fn acos(&self, x: f32) -> f32;
    /// `e^x`.
    fn exp(&self, x: f32) -> f32;
    /// The IEEE square root (`sqrt(x)`).
    ///
    /// Default body: [`crate::math::sqrt`] (correctly rounded IEEE `sqrtf`, folding any NaN result
    /// to [`crate::float::CANONICAL_NAN_BITS`] while preserving `-0.0`). [`LibmBare`] overrides it
    /// to pass bare `libm::sqrtf` NaN results through untouched.
    #[inline]
    fn sqrt(&self, x: f32) -> f32 {
        math::sqrt(x)
    }
    /// The IEEE square root of an `f64` (`sqrt(x)`).
    ///
    /// Default body: [`crate::math::sqrt_f64`] (correctly rounded IEEE `sqrt`, folding any NaN
    /// result to [`crate::float::CANONICAL_NAN_BITS_F64`] while preserving `-0.0`). The `f64`
    /// geometry builders (ADR-14145's named `f64` sites) take their square roots here.
    /// [`LibmBare`] overrides it to pass bare `libm::sqrt` NaN results through untouched.
    #[inline]
    fn sqrt_f64(&self, x: f64) -> f64 {
        math::sqrt_f64(x)
    }
    /// `tan(x)`.
    ///
    /// Default body: [`crate::math::tan`] (pinned `libm::tanf`), folding any NaN result (such as
    /// `tan(±inf)` or a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving
    /// signed zeros and non-NaN bits.
    #[inline]
    fn tan(&self, x: f32) -> f32 {
        nan_canonical(math::tan(x))
    }
    /// `asin(x)` in `[-π/2, π/2]`.
    ///
    /// Default body: [`crate::math::asin`] (pinned `libm::asinf`), folding any NaN result (outside
    /// `[-1, 1]` or a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving
    /// signed zeros and non-NaN bits.
    #[inline]
    fn asin(&self, x: f32) -> f32 {
        nan_canonical(math::asin(x))
    }
    /// `atan(x)` in `[-π/2, π/2]`.
    ///
    /// Default body: [`crate::math::atan`] (pinned `libm::atanf`), folding any NaN result to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving signed zeros and non-NaN bits.
    #[inline]
    fn atan(&self, x: f32) -> f32 {
        nan_canonical(math::atan(x))
    }
    /// `x^y` (`powf(x, y)`).
    ///
    /// Default body: [`crate::math::powf`] (pinned `libm::powf`), folding any NaN result (such as
    /// negative finite `x` with non-integer `y`, or a NaN argument) to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving signed zeros and non-NaN bits.
    #[inline]
    fn powf(&self, x: f32, y: f32) -> f32 {
        nan_canonical(math::powf(x, y))
    }
    /// `2^x`.
    ///
    /// Default body: [`crate::math::exp2`] (pinned `libm::exp2f`), folding any NaN result to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving non-NaN bits.
    #[inline]
    fn exp2(&self, x: f32) -> f32 {
        nan_canonical(math::exp2(x))
    }
    /// `e^x - 1`, accurate near `x = 0`.
    ///
    /// Default body: [`crate::math::exp_m1`] (pinned `libm::expm1f`), folding any NaN result to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving signed zeros and non-NaN bits.
    #[inline]
    fn exp_m1(&self, x: f32) -> f32 {
        nan_canonical(math::exp_m1(x))
    }
    /// Natural logarithm `ln(x)`.
    ///
    /// Default body: [`crate::math::ln`] (pinned `libm::logf`), folding any NaN result (`x < 0` or
    /// a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving non-NaN bits.
    #[inline]
    fn ln(&self, x: f32) -> f32 {
        nan_canonical(math::ln(x))
    }
    /// `ln(1 + x)`, accurate near `x = 0`.
    ///
    /// Default body: [`crate::math::ln_1p`] (pinned `libm::log1pf`), folding any NaN result
    /// (`x < -1` or a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving
    /// signed zeros and non-NaN bits.
    #[inline]
    fn ln_1p(&self, x: f32) -> f32 {
        nan_canonical(math::ln_1p(x))
    }
    /// Base-`base` logarithm, computed as `ln(x) / ln(base)`.
    ///
    /// Default body: [`crate::math::log`] (`math::ln(x) / math::ln(base)`), folding any NaN result
    /// to [`crate::float::CANONICAL_NAN_BITS`] while preserving signed zeros and non-NaN bits.
    #[inline]
    fn log(&self, x: f32, base: f32) -> f32 {
        nan_canonical(math::log(x, base))
    }
    /// Base-2 logarithm `log2(x)`.
    ///
    /// Default body: [`crate::math::log2`] (pinned `libm::log2f`), folding any NaN result (`x < 0`
    /// or a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving non-NaN bits.
    #[inline]
    fn log2(&self, x: f32) -> f32 {
        nan_canonical(math::log2(x))
    }
    /// Base-10 logarithm `log10(x)`.
    ///
    /// Default body: [`crate::math::log10`] (pinned `libm::log10f`), folding any NaN result
    /// (`x < 0` or a NaN argument) to [`crate::float::CANONICAL_NAN_BITS`] while preserving
    /// non-NaN bits.
    #[inline]
    fn log10(&self, x: f32) -> f32 {
        nan_canonical(math::log10(x))
    }
    /// Cube root `cbrt(x)`, defined for negative `x`.
    ///
    /// Default body: [`crate::math::cbrt`] (pinned `libm::cbrtf`), folding any NaN result to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving signed zeros and non-NaN bits.
    #[inline]
    fn cbrt(&self, x: f32) -> f32 {
        nan_canonical(math::cbrt(x))
    }
    /// Euclidean length `sqrt(x² + y²)` without intermediate overflow.
    ///
    /// Default body: [`crate::math::hypot`] (pinned `libm::hypotf`), folding any NaN result to
    /// [`crate::float::CANONICAL_NAN_BITS`] while preserving non-NaN bits.
    #[inline]
    fn hypot(&self, x: f32, y: f32) -> f32 {
        nan_canonical(math::hypot(x, y))
    }
    /// `(sin x, cos x)` by the small-angle Taylor polynomials in [`crate::portable::sin_cos_small`].
    ///
    /// Default body: [`crate::portable::sin_cos_small`]. `x` is clamped to ±0.5 rad, sin runs through
    /// `x^9` and cos through `x^8`. This is not [`DetMath::sin_cos`]: that method is the provider's
    /// full-range sine and cosine (range reduction on [`crate::PortableTrig`], pinned libm on
    /// [`PinnedLibm`]), and the two bit streams differ. A step that rotates a heading by a fraction
    /// of a radian per tick calls this so every provider, including [`PinnedLibm`], stays on the
    /// Taylor polynomial.
    #[inline]
    fn sin_cos_taylor_small(&self, x: f32) -> (f32, f32) {
        crate::portable::sin_cos_small(x)
    }
    /// `e^-x` for `x >= 0` by the degree-7 Taylor polynomial in [`crate::portable::exp_neg`].
    ///
    /// Default body: [`crate::portable::exp_neg`]. A negative or NaN `x` returns 1, and `x >= 30`
    /// returns 0. This is not [`DetMath::exp`] of `-x`: that method is the provider's exponential,
    /// and the two bit streams differ. A fade curve that was written against this polynomial calls
    /// this so every provider stays on it.
    #[inline]
    fn exp_neg_taylor(&self, x: f32) -> f32 {
        crate::portable::exp_neg(x)
    }
}

/// The pinned libm provider: [`crate::math`] (libm 0.2.16 exactly, with the canonical correctly rounded
/// `atan2`; ADR-8012 A-4, ADR-8013, ADR-8876, ADR-11128), except that every NaN result is the canonical
/// NaN ([`crate::float::CANONICAL_NAN_BITS`]). Its bits are [`crate::PINNED_LIBM_BITS_VERSION`].
///
/// libm makes a NaN for `sin(±inf)`, `cos(±inf)` and `acos` outside `[-1, 1]` by arithmetic on the
/// input, so the hardware picks its sign: `0xffc0_0000` on x86-64, `0x7fc0_0000` on aarch64. The
/// provider folds those (and any NaN passed through) so a Strict state never holds host-dependent
/// bits. Signed zeros and every non-NaN result are the module's bits unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PinnedLibm;

impl DetMath for PinnedLibm {
    fn name(&self) -> &'static str {
        "pinned-libm"
    }
    #[inline]
    fn sin(&self, x: f32) -> f32 {
        nan_canonical(math::sin(x))
    }
    #[inline]
    fn cos(&self, x: f32) -> f32 {
        nan_canonical(math::cos(x))
    }
    #[inline]
    fn sin_cos(&self, x: f32) -> (f32, f32) {
        let (s, c) = math::sin_cos(x);
        (nan_canonical(s), nan_canonical(c))
    }
    #[inline]
    fn atan2(&self, y: f32, x: f32) -> f32 {
        math::atan2(y, x)
    }
    #[inline]
    fn acos(&self, x: f32) -> f32 {
        nan_canonical(math::acos(x))
    }
    #[inline]
    fn exp(&self, x: f32) -> f32 {
        nan_canonical(math::exp(x))
    }
}

/// `x`, or the canonical NaN when `x` is a NaN of any sign or payload. Unlike
/// [`crate::float::canonical`] it keeps `-0.0`, so a non-NaN result keeps its exact bits.
#[inline]
fn nan_canonical(x: f32) -> f32 {
    if x.is_nan() {
        f32::from_bits(crate::float::CANONICAL_NAN_BITS)
    } else {
        x
    }
}

/// The bare pinned `libm` provider: **math-bits version 0** (ADR-14321).
///
/// Overrides every [`DetMath`] method with bare `libm` 0.2.16 calls (no default bodies inherited):
///
/// - [`DetMath::atan2`] applies [`crate::float::canon_zero`] to `y` and `x`, calls
///   [`crate::math::atan2_libm`], and applies [`crate::float::canonical_f32_bits`] to the result
///   (so signed-zero inputs become `+0.0`, zero results become `+0.0`, and NaN results become
///   `0x7fc0_0000`).
/// - [`DetMath::log`] computes `math::ln(x) / math::ln(base)`.
/// - Every other method — including [`DetMath::sqrt`] and [`DetMath::sqrt_f64`] — returns the bare
///   pinned `libm` 0.2.16 result untouched.
///
/// Results are bit-identical across targets for non-NaN results; a NaN result keeps the host's
/// sign and payload, as math-bits version 0 did.
///
/// [`PinnedLibm`] stays Regia's default provider; a game selects `LibmBare` explicitly when it
/// needs version-0 bit compatibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LibmBare;

impl DetMath for LibmBare {
    fn name(&self) -> &'static str {
        "libm-bare"
    }
    #[inline]
    fn sin(&self, x: f32) -> f32 {
        math::sin(x)
    }
    #[inline]
    fn cos(&self, x: f32) -> f32 {
        math::cos(x)
    }
    #[inline]
    fn sin_cos(&self, x: f32) -> (f32, f32) {
        math::sin_cos(x)
    }
    #[inline]
    fn atan2(&self, y: f32, x: f32) -> f32 {
        f32::from_bits(float::canonical_f32_bits(math::atan2_libm(
            float::canon_zero(y),
            float::canon_zero(x),
        )))
    }
    #[inline]
    fn acos(&self, x: f32) -> f32 {
        math::acos(x)
    }
    #[inline]
    fn exp(&self, x: f32) -> f32 {
        math::exp(x)
    }
    #[inline]
    fn sqrt(&self, x: f32) -> f32 {
        math::sqrt_libm(x)
    }
    #[inline]
    fn sqrt_f64(&self, x: f64) -> f64 {
        math::sqrt_f64_libm(x)
    }
    #[inline]
    fn tan(&self, x: f32) -> f32 {
        math::tan(x)
    }
    #[inline]
    fn asin(&self, x: f32) -> f32 {
        math::asin(x)
    }
    #[inline]
    fn atan(&self, x: f32) -> f32 {
        math::atan(x)
    }
    #[inline]
    fn powf(&self, x: f32, y: f32) -> f32 {
        math::powf(x, y)
    }
    #[inline]
    fn exp2(&self, x: f32) -> f32 {
        math::exp2(x)
    }
    #[inline]
    fn exp_m1(&self, x: f32) -> f32 {
        math::exp_m1(x)
    }
    #[inline]
    fn ln(&self, x: f32) -> f32 {
        math::ln(x)
    }
    #[inline]
    fn ln_1p(&self, x: f32) -> f32 {
        math::ln_1p(x)
    }
    #[inline]
    fn log(&self, x: f32, base: f32) -> f32 {
        math::log(x, base)
    }
    #[inline]
    fn log2(&self, x: f32) -> f32 {
        math::log2(x)
    }
    #[inline]
    fn log10(&self, x: f32) -> f32 {
        math::log10(x)
    }
    #[inline]
    fn cbrt(&self, x: f32) -> f32 {
        math::cbrt(x)
    }
    #[inline]
    fn hypot(&self, x: f32, y: f32) -> f32 {
        math::hypot(x, y)
    }
}

/// The portable core trigonometry and exponential provider: [`crate::portable`] uses only
/// `+ - * /`, comparisons, `floor` and the IEEE square root for those methods. The widened
/// methods inherit [`DetMath`]'s canonical-NaN pinned-libm defaults.
///
/// `sin`, `cos` and `atan2` are the ported functions of [`crate::portable`] bit for bit (a non-finite
/// angle gives `sin 0`, `cos 1`; a non-finite `atan2` input gives `0`); `acos` and `exp` are this crate's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PortableTrig;

impl DetMath for PortableTrig {
    fn name(&self) -> &'static str {
        "portable-trig"
    }
    #[inline]
    fn sin(&self, x: f32) -> f32 {
        portable::sin_cos_angle(x).0
    }
    #[inline]
    fn cos(&self, x: f32) -> f32 {
        portable::sin_cos_angle(x).1
    }
    #[inline]
    fn sin_cos(&self, x: f32) -> (f32, f32) {
        portable::sin_cos_angle(x)
    }
    #[inline]
    fn atan2(&self, y: f32, x: f32) -> f32 {
        portable::atan2(y, x)
    }
    #[inline]
    fn acos(&self, x: f32) -> f32 {
        portable::acos(x)
    }
    #[inline]
    fn exp(&self, x: f32) -> f32 {
        portable::exp(x)
    }
}

#[cfg(test)]
mod tests {
    use super::{DetMath, LibmBare, Mode, PinnedLibm, PortableTrig};
    use crate::{float, math};

    #[test]
    fn pinned_libm_is_the_math_module_bit_for_bit() {
        let m = PinnedLibm;
        let mut x = -10.0f32;
        while x < 10.0 {
            assert_eq!(m.sin(x).to_bits(), math::sin(x).to_bits());
            assert_eq!(m.cos(x).to_bits(), math::cos(x).to_bits());
            assert_eq!(m.exp(x).to_bits(), math::exp(x).to_bits());
            assert_eq!(m.atan2(x, 1.5 - x).to_bits(), math::atan2(x, 1.5 - x).to_bits());
            assert_eq!(m.acos(x / 10.0).to_bits(), math::acos(x / 10.0).to_bits());
            assert_eq!(m.sqrt(x).to_bits(), math::sqrt(x).to_bits());
            x += 0.0371;
        }
    }

    /// Each NaN libm makes takes the host's sign; `PinnedLibm` and every default `DetMath` body
    /// (inherited by both `PinnedLibm` and `PortableTrig`) return the one canonical NaN instead,
    /// for made and passed-through NaNs alike, and keep signed zeros.
    #[test]
    fn pinned_libm_nan_results_are_canonical() {
        let canon = float::CANONICAL_NAN_BITS;
        let canon_f64 = float::CANONICAL_NAN_BITS_F64;
        let odd_nan = f32::from_bits(0xffc0_1234);
        let odd_nan_f64 = f64::from_bits(0xfff8_0000_0000_1234);
        let m = PinnedLibm;
        for x in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN, odd_nan] {
            assert_eq!(m.sin(x).to_bits(), canon, "sin({x})");
            assert_eq!(m.cos(x).to_bits(), canon, "cos({x})");
            let (s, c) = m.sin_cos(x);
            assert_eq!((s.to_bits(), c.to_bits()), (canon, canon), "sin_cos({x})");
        }
        for x in [1.5f32, -2.0, f32::INFINITY, f32::NEG_INFINITY, odd_nan] {
            assert_eq!(m.acos(x).to_bits(), canon, "acos({x})");
        }
        assert_eq!(m.exp(odd_nan).to_bits(), canon);
        assert_eq!(m.atan2(odd_nan, 1.0).to_bits(), canon);
        assert_eq!(m.sqrt(-1.0).to_bits(), canon);
        assert_eq!(m.sin(-0.0).to_bits(), (-0.0f32).to_bits());

        // Widened methods (default bodies): both existing providers fold every NaN to canonical.
        let providers: [&dyn DetMath; 2] = [&PinnedLibm, &PortableTrig];
        for p in providers {
            let name = p.name();
            for x in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN, odd_nan] {
                assert_eq!(p.tan(x).to_bits(), canon, "{name} tan({x})");
            }
            for x in [2.0f32, -2.0, f32::INFINITY, f32::NEG_INFINITY, odd_nan] {
                assert_eq!(p.asin(x).to_bits(), canon, "{name} asin({x})");
            }
            assert_eq!(p.atan(odd_nan).to_bits(), canon, "{name} atan(odd_nan)");
            for (x, y) in [(-1.0f32, 0.5f32), (odd_nan, 2.0), (2.0, odd_nan)] {
                assert_eq!(p.powf(x, y).to_bits(), canon, "{name} powf({x}, {y})");
            }
            assert_eq!(p.exp2(odd_nan).to_bits(), canon, "{name} exp2(odd_nan)");
            assert_eq!(p.exp_m1(odd_nan).to_bits(), canon, "{name} exp_m1(odd_nan)");
            for x in [-1.0f32, f32::NEG_INFINITY, odd_nan] {
                assert_eq!(p.ln(x).to_bits(), canon, "{name} ln({x})");
                assert_eq!(p.log2(x).to_bits(), canon, "{name} log2({x})");
                assert_eq!(p.log10(x).to_bits(), canon, "{name} log10({x})");
            }
            for x in [-2.0f32, f32::NEG_INFINITY, odd_nan] {
                assert_eq!(p.ln_1p(x).to_bits(), canon, "{name} ln_1p({x})");
            }
            for (x, base) in [(-1.0f32, 2.0f32), (2.0, -1.0), (1.0, 1.0), (odd_nan, 2.0)] {
                assert_eq!(p.log(x, base).to_bits(), canon, "{name} log({x}, {base})");
            }
            assert_eq!(p.cbrt(odd_nan).to_bits(), canon, "{name} cbrt(odd_nan)");
            assert_eq!(p.hypot(odd_nan, 1.0).to_bits(), canon, "{name} hypot(odd_nan, 1)");
            assert_eq!(p.hypot(1.0, odd_nan).to_bits(), canon, "{name} hypot(1, odd_nan)");
            for x in [-1.0f64, f64::NEG_INFINITY, f64::NAN, odd_nan_f64] {
                assert_eq!(p.sqrt_f64(x).to_bits(), canon_f64, "{name} sqrt_f64({x})");
            }

            // Signed zeros stay intact through the default bodies.
            assert_eq!(p.tan(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} tan(-0)");
            assert_eq!(p.asin(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} asin(-0)");
            assert_eq!(p.atan(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} atan(-0)");
            assert_eq!(p.exp_m1(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} exp_m1(-0)");
            assert_eq!(p.ln_1p(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} ln_1p(-0)");
            assert_eq!(p.cbrt(-0.0).to_bits(), (-0.0f32).to_bits(), "{name} cbrt(-0)");
        }
    }

    /// `LibmBare` keeps math-bits version 0: bare libm everywhere (passing NaN results through
    /// untouched) except `atan2`, which canonicalizes signed-zero inputs and the output bits.
    #[test]
    fn libm_bare_keeps_version_0_bits() {
        let m = LibmBare;
        assert_eq!(m.name(), "libm-bare");

        // atan2: signed-zero inputs canonicalize to +0 before libm::atan2f; NaN output is 0x7fc00000.
        assert_eq!(m.atan2(-0.0, -1.0).to_bits(), core::f32::consts::PI.to_bits());
        assert_eq!(m.atan2(-0.0, 1.0).to_bits(), 0);
        assert_eq!(
            m.atan2(f32::from_bits(0xffc0_1234), 1.0).to_bits(),
            float::CANONICAL_NAN_BITS
        );

        // Every other method passes libm's result through untouched, including NaN bit patterns.
        let odd_nan = f32::from_bits(0xffc0_1234);
        let odd_nan_f64 = f64::from_bits(0xfff8_0000_0000_1234);
        assert_eq!(m.sin(odd_nan).to_bits(), math::sin(odd_nan).to_bits());
        assert_eq!(m.cos(odd_nan).to_bits(), math::cos(odd_nan).to_bits());
        assert_eq!(m.tan(odd_nan).to_bits(), math::tan(odd_nan).to_bits());
        assert_eq!(m.asin(2.0).to_bits(), math::asin(2.0).to_bits());
        assert_eq!(m.acos(2.0).to_bits(), math::acos(2.0).to_bits());
        assert_eq!(m.atan(odd_nan).to_bits(), math::atan(odd_nan).to_bits());
        assert_eq!(m.exp(odd_nan).to_bits(), math::exp(odd_nan).to_bits());
        assert_eq!(m.exp2(odd_nan).to_bits(), math::exp2(odd_nan).to_bits());
        assert_eq!(m.exp_m1(odd_nan).to_bits(), math::exp_m1(odd_nan).to_bits());
        assert_eq!(m.ln(-1.0).to_bits(), math::ln(-1.0).to_bits());
        assert_eq!(m.ln_1p(-2.0).to_bits(), math::ln_1p(-2.0).to_bits());
        assert_eq!(m.log(-1.0, 2.0).to_bits(), math::log(-1.0, 2.0).to_bits());
        assert_eq!(m.log2(-1.0).to_bits(), math::log2(-1.0).to_bits());
        assert_eq!(m.log10(-1.0).to_bits(), math::log10(-1.0).to_bits());
        assert_eq!(m.powf(-1.0, 0.5).to_bits(), math::powf(-1.0, 0.5).to_bits());
        assert_eq!(m.cbrt(odd_nan).to_bits(), math::cbrt(odd_nan).to_bits());
        assert_eq!(
            m.hypot(odd_nan, 1.0).to_bits(),
            math::hypot(odd_nan, 1.0).to_bits()
        );
        assert_eq!(m.sqrt(-1.0).to_bits(), math::sqrt_libm(-1.0).to_bits());
        assert_eq!(
            m.sqrt_f64(odd_nan_f64).to_bits(),
            math::sqrt_f64_libm(odd_nan_f64).to_bits()
        );
    }

    /// The `f64` square root is shared: both providers give `math::sqrt_f64`'s bits, the canonical
    /// `f64` NaN for a negative or NaN input, and keep `-0`.
    #[test]
    fn sqrt_f64_is_shared_and_folds_nan() {
        let canon = crate::float::CANONICAL_NAN_BITS_F64;
        let providers: [&dyn DetMath; 2] = [&PinnedLibm, &PortableTrig];
        for m in providers {
            let mut x = 0.0f64;
            while x < 1.0e6 {
                assert_eq!(
                    m.sqrt_f64(x).to_bits(),
                    math::sqrt_f64(x).to_bits(),
                    "{} {x}",
                    m.name()
                );
                x = x * 1.37 + 0.11;
            }
            for x in [
                -1.0f64,
                f64::NEG_INFINITY,
                f64::NAN,
                f64::from_bits(0xfff8_0000_0000_1234),
            ] {
                assert_eq!(m.sqrt_f64(x).to_bits(), canon, "{} sqrt_f64({x})", m.name());
            }
            assert_eq!(m.sqrt_f64(-0.0).to_bits(), (-0.0f64).to_bits());
            assert_eq!(m.sqrt_f64(4.0).to_bits(), 2.0f64.to_bits());
        }
    }

    #[test]
    fn sin_cos_agrees_with_single_calls_for_both_providers() {
        let providers: [&dyn DetMath; 2] = [&PinnedLibm, &PortableTrig];
        for m in providers {
            let mut x = -40.0f32;
            while x < 40.0 {
                let (s, c) = m.sin_cos(x);
                assert_eq!(s.to_bits(), m.sin(x).to_bits(), "{} sin({x})", m.name());
                assert_eq!(c.to_bits(), m.cos(x).to_bits(), "{} cos({x})", m.name());
                x += 0.173;
            }
        }
    }

    #[test]
    fn providers_agree_to_within_their_accuracy() {
        let mut x = -3.0f32;
        while x < 3.0 {
            assert!((PinnedLibm.sin(x) - PortableTrig.sin(x)).abs() < 3e-6, "sin({x})");
            assert!((PinnedLibm.cos(x) - PortableTrig.cos(x)).abs() < 3e-6, "cos({x})");
            assert!(
                (PinnedLibm.atan2(x, 0.7) - PortableTrig.atan2(x, 0.7)).abs() < 2e-6,
                "atan2({x})"
            );
            let rel = (PinnedLibm.exp(x) - PortableTrig.exp(x)).abs() / PinnedLibm.exp(x);
            assert!(rel < 4e-7, "exp({x}) rel {rel}");
            x += 0.011;
        }
    }

    #[test]
    fn mode_flags_and_strict_guard() {
        assert!(Mode::Strict.is_strict());
        assert!(Mode::Strict.bit_identical_across_targets());
        assert!(!Mode::Fast.bit_identical_across_targets());
        assert!(Mode::Fast.enter_step().is_none());
        let report = Mode::Strict.enter_step().expect("strict runs the guard");
        assert!(report.was_default() || report.supported);
        // After the guard the thread is in the default environment.
        assert!(crate::fpu::read_fp_env().was_default());
    }

    /// A planted flush-to-zero is reported by the strict guard and cleared.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn strict_guard_clears_planted_flush_to_zero() {
        let planted = crate::fpu::set_flush_to_zero_for_tests();
        if !planted.supported {
            return;
        }
        let report = Mode::Strict.enter_step().expect("strict runs the guard");
        assert!(report.flush_to_zero, "the guard saw the planted FTZ: {report:?}");
        assert!(crate::fpu::read_fp_env().was_default());
    }

    /// The small-angle and `e^-x` polynomials are the portable functions on every provider, including
    /// one whose [`DetMath::sin_cos`] and [`DetMath::exp`] are pinned libm.
    #[test]
    fn taylor_hooks_are_the_portable_polynomials_on_every_provider() {
        let xs = [-0.5_f32, -0.02, 0.0, 0.02, 0.5, 2.0, f32::NAN];
        for x in xs {
            let poly = crate::portable::sin_cos_small(x);
            for (s, c) in [
                PinnedLibm.sin_cos_taylor_small(x),
                PortableTrig.sin_cos_taylor_small(x),
            ] {
                assert_eq!(s.to_bits(), poly.0.to_bits());
                assert_eq!(c.to_bits(), poly.1.to_bits());
            }
            let fade = crate::portable::exp_neg(x);
            assert_eq!(PinnedLibm.exp_neg_taylor(x).to_bits(), fade.to_bits());
            assert_eq!(PortableTrig.exp_neg_taylor(x).to_bits(), fade.to_bits());
        }
        // A value inside the small-angle clamp differs from the full-range provider sine.
        let x = 0.4_f32;
        assert_ne!(
            PortableTrig.sin_cos_taylor_small(x).0.to_bits(),
            PortableTrig.sin_cos(x).0.to_bits()
        );
    }
}
