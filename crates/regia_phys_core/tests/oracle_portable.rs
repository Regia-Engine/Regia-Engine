// SPDX-License-Identifier: MPL-2.0
// ADR-14205. Test only. The `oracle` module holds the reference implementation's scalar and vector
// helpers, copied token for token (rustfmt layout only, `pub(crate)` made `pub`), with a minimal
// `Vec3` standing in for its component type. They are what the differential tests below compare
// `regia_phys_core::portable` with.

//! Differential oracle: `regia_phys_core::portable` and `portable::vec` against the source module's
//! functions, bit for bit, on seeded inputs.
//!
//! The source functions call std `clamp`, `sqrt`, `max` and `min`; the ports use explicit
//! comparisons and the crate's IEEE square root. Each test draws its inputs from a fixed-seed PCG32
//! (the generator of `regia_core::math::Rng`, checked against its reference vector below) and compares
//! `to_bits` of every output. The one exception is a zero result of `toward_zero`: the source's std
//! `max(0.0)`/`min(0.0)` leaves the sign of a zero result to the target, the port returns `+0.0`.

use regia_phys_core::PinnedLibm;
use regia_phys_core::portable::{self, vec};

#[expect(
    clippy::disallowed_methods,
    reason = "the oracle is the source's code as written (std clamp, sqrt, max, min); never run in a tick (ADR-14205)"
)]
mod oracle {
    //! The source module's helpers, unchanged.

    /// The source's vector component type, reduced to what the helpers use.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Vec3 {
        pub x: f32,
        pub y: f32,
        pub z: f32,
    }

    impl Vec3 {
        pub const fn new(x: f32, y: f32, z: f32) -> Self {
            Self { x, y, z }
        }
    }

    /// `(sin x, cos x)` for a small angle, by Taylor polynomials (sin to `x^9`, cos to `x^8`).
    ///
    /// `x` is clamped to `±0.5` rad; there the truncation error is below `1e-9` for sin and `1e-8` for
    /// cos. A tick turns at most `omega * dt` (a few hundredths of a radian), far inside that range.
    pub fn sin_cos_small(x: f32) -> (f32, f32) {
        let x = x.clamp(-0.5, 0.5);
        let x2 = x * x;
        let sin = x
            * (1.0 + x2 * (-1.0 / 6.0 + x2 * (1.0 / 120.0 + x2 * (-1.0 / 5040.0 + x2 * (1.0 / 362_880.0)))));
        let cos = 1.0 + x2 * (-0.5 + x2 * (1.0 / 24.0 + x2 * (-1.0 / 720.0 + x2 * (1.0 / 40_320.0))));
        (sin, cos)
    }

    /// Sine/cosine over the firing elevation range, using two angle doublings.
    pub fn sin_cos_elevation(angle: f32) -> (f32, f32) {
        let (mut s, mut c) =
            sin_cos_small(angle.clamp(-std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2) * 0.25);
        for _ in 0..2 {
            (s, c) = (2.0 * s * c, c * c - s * s);
        }
        (s, c)
    }

    /// Deterministic `(sin angle, cos angle)` for any finite angle in radians, built from
    /// [`sin_cos_elevation`] with plain IEEE arithmetic (no platform libm).
    pub fn sin_cos_angle(angle: f32) -> (f32, f32) {
        if !angle.is_finite() {
            return (0.0, 1.0);
        }
        let tau = std::f32::consts::TAU;
        let pi = std::f32::consts::PI;
        let turns = ((angle + pi) / tau).floor();
        let mut a = angle - turns * tau;
        let mut sign_cos = 1.0f32;
        if a > std::f32::consts::FRAC_PI_2 {
            a = pi - a;
            sign_cos = -1.0;
        } else if a < -std::f32::consts::FRAC_PI_2 {
            a = -pi - a;
            sign_cos = -1.0;
        }
        let (s, c) = sin_cos_elevation(a);
        (s, c * sign_cos)
    }

    /// Deterministic `atan2(y, x)` in radians (`[-pi, pi]`) for any finite `(y, x)`, built from
    /// `+ - * /`, comparisons and `sqrt` (no platform libm).
    ///
    /// Non-finite inputs and `(0.0, 0.0)` return `0.0`.
    pub fn atan2(y: f32, x: f32) -> f32 {
        if !y.is_finite() || !x.is_finite() {
            return 0.0;
        }
        if x == 0.0 {
            return if y > 0.0 {
                std::f32::consts::FRAC_PI_2
            } else if y < 0.0 {
                -std::f32::consts::FRAC_PI_2
            } else {
                0.0
            };
        }
        if y == 0.0 {
            return if x < 0.0 { std::f32::consts::PI } else { 0.0 };
        }
        let ax = x.abs();
        let ay = y.abs();
        let (t, swap) = if ay <= ax {
            (ay / ax, false)
        } else {
            (ax / ay, true)
        };
        // Two half-angle reductions (`atan(t) = 2 * atan(t / (1 + sqrt(1 + t^2)))`) bring `t` from
        // `[0, 1]` into `[0, tan(pi/16)]` (~0.1989), where a degree-9 Taylor polynomial has
        // truncation error below `2e-9` (well inside `f32` precision).
        let u = t / (1.0 + (1.0 + t * t).sqrt());
        let u = u / (1.0 + (1.0 + u * u).sqrt());
        let u2 = u * u;
        let base =
            (4.0 * u) * (1.0 + u2 * (-1.0 / 3.0 + u2 * (1.0 / 5.0 + u2 * (-1.0 / 7.0 + u2 * (1.0 / 9.0)))));
        let mut angle = if swap {
            std::f32::consts::FRAC_PI_2 - base
        } else {
            base
        };
        if x < 0.0 {
            angle = std::f32::consts::PI - angle;
        }
        if y < 0.0 { -angle } else { angle }
    }

    /// `e^-x` for `x >= 0` (negative or NaN `x` gives 1, `x >= 30` gives 0), with plain arithmetic:
    /// a degree-7 Taylor polynomial of `e^-(x/32)`, squared five times. Relative error below `1e-3`
    /// over the range, far inside what the hover tuning needs; identical on every machine.
    pub fn exp_neg(x: f32) -> f32 {
        if x.is_nan() || x <= 0.0 {
            return 1.0;
        }
        if x >= 30.0 {
            return 0.0;
        }
        let y = x / 32.0;
        let mut e = 1.0
            - y * (1.0
                - y / 2.0
                    * (1.0
                        - y / 3.0 * (1.0 - y / 4.0 * (1.0 - y / 5.0 * (1.0 - y / 6.0 * (1.0 - y / 7.0))))));
        for _ in 0..5 {
            e *= e;
        }
        e
    }

    /// `v / |v|`, or `fallback` when `v` is too short (or not finite) to have a direction.
    pub fn normalize_or(v: Vec3, fallback: Vec3) -> Vec3 {
        let len2 = v.x * v.x + v.y * v.y + v.z * v.z;
        if len2.is_finite() && len2 > 1e-12 {
            let inv = 1.0 / len2.sqrt();
            Vec3::new(v.x * inv, v.y * inv, v.z * inv)
        } else {
            fallback
        }
    }

    /// Cross product `a × b` (right-handed).
    pub fn cross(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(
            a.y * b.z - a.z * b.y,
            a.z * b.x - a.x * b.z,
            a.x * b.y - a.y * b.x,
        )
    }

    /// Move `value` towards 0 by at most `amount`, never past it.
    pub fn toward_zero(value: f32, amount: f32) -> f32 {
        if value > 0.0 {
            (value - amount).max(0.0)
        } else {
            (value + amount).min(0.0)
        }
    }

    /// A finite value or 0.
    pub fn finite_or_zero(v: f32) -> f32 {
        if v.is_finite() { v } else { 0.0 }
    }

    /// `a + b`.
    pub fn add(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(a.x + b.x, a.y + b.y, a.z + b.z)
    }

    /// `a - b`.
    pub fn sub(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z)
    }

    /// `a * k`.
    pub fn scale(a: Vec3, k: f32) -> Vec3 {
        Vec3::new(a.x * k, a.y * k, a.z * k)
    }

    /// Dot product.
    pub fn dot(a: Vec3, b: Vec3) -> f32 {
        a.x * b.x + a.y * b.y + a.z * b.z
    }
}

use oracle::Vec3;

/// Cases per function.
const CASES: usize = 20_000;

/// The PCG32 of `regia_core::math::Rng` (`with_stream`, `next_u32`, `f32`), restated here because
/// this crate does not depend on `regia_core`; [`input_rng_is_the_reference_pcg32`] checks it.
struct InputRng {
    state: u64,
    inc: u64,
}

impl InputRng {
    fn with_stream(seed: u64, stream: u64) -> Self {
        let mut rng = Self {
            state: 0,
            inc: (stream << 1) | 1,
        };
        rng.next_u32();
        rng.state = rng.state.wrapping_add(seed);
        rng.next_u32();
        rng
    }

    fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 * (1.0 / (1u32 << 24) as f32)
    }

    /// Uniform in `[-limit, limit)`.
    fn span(&mut self, limit: f32) -> f32 {
        (self.unit() * 2.0 - 1.0) * limit
    }

    /// A mix of input classes: any bit pattern (NaN, infinities, subnormals included), a few exact
    /// edge values, and uniform values in `[-limit, limit)`.
    fn input(&mut self, limit: f32) -> f32 {
        const EDGES: [f32; 12] = [
            0.0,
            -0.0,
            0.5,
            -0.5,
            std::f32::consts::FRAC_PI_2,
            -std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
            30.0,
            f32::MIN_POSITIVE,
            1.0e-40,
            f32::INFINITY,
            f32::NAN,
        ];
        match self.next_u32() % 8 {
            0 => f32::from_bits(self.next_u32()),
            1 => EDGES[(self.next_u32() % EDGES.len() as u32) as usize],
            _ => self.span(limit),
        }
    }

    fn vec3(&mut self, limit: f32) -> [f32; 3] {
        [self.input(limit), self.input(limit), self.input(limit)]
    }
}

fn to_vec3(v: [f32; 3]) -> Vec3 {
    Vec3::new(v[0], v[1], v[2])
}

fn bits3(v: [f32; 3]) -> [u32; 3] {
    v.map(f32::to_bits)
}

fn oracle_bits3(v: Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

fn pair_bits(p: (f32, f32)) -> (u32, u32) {
    (p.0.to_bits(), p.1.to_bits())
}

#[test]
fn input_rng_is_the_reference_pcg32() {
    let mut rng = InputRng::with_stream(42, 54);
    let got: Vec<u32> = (0..6).map(|_| rng.next_u32()).collect();
    assert_eq!(
        got,
        [
            0xa15c_02b7,
            0x7b47_f409,
            0xba1d_3330,
            0x83d2_f293,
            0xbfa4_784b,
            0xcbed_606e
        ]
    );
}

#[test]
fn trig_matches_the_source_bit_for_bit() {
    let mut rng = InputRng::with_stream(0x0e1a_c1e5, 1);
    for case in 0..CASES {
        let x = rng.input(0.8);
        assert_eq!(
            pair_bits(portable::sin_cos_small(x)),
            pair_bits(oracle::sin_cos_small(x)),
            "case {case}: sin_cos_small({x:e}) [{:#010x}]",
            x.to_bits()
        );
        let x = rng.input(2.5);
        assert_eq!(
            pair_bits(portable::sin_cos_elevation(x)),
            pair_bits(oracle::sin_cos_elevation(x)),
            "case {case}: sin_cos_elevation({x:e}) [{:#010x}]",
            x.to_bits()
        );
        let limit = if case % 2 == 0 { 8.0 } else { 1.0e4 };
        let x = rng.input(limit);
        assert_eq!(
            pair_bits(portable::sin_cos_angle(x)),
            pair_bits(oracle::sin_cos_angle(x)),
            "case {case}: sin_cos_angle({x:e}) [{:#010x}]",
            x.to_bits()
        );
        let (y, x) = (rng.input(50.0), rng.input(50.0));
        assert_eq!(
            portable::atan2(y, x).to_bits(),
            oracle::atan2(y, x).to_bits(),
            "case {case}: atan2({y:e}, {x:e}) [{:#010x}, {:#010x}]",
            y.to_bits(),
            x.to_bits()
        );
        let x = rng.input(35.0);
        assert_eq!(
            portable::exp_neg(x).to_bits(),
            oracle::exp_neg(x).to_bits(),
            "case {case}: exp_neg({x:e}) [{:#010x}]",
            x.to_bits()
        );
    }
}

#[test]
fn vector_helpers_match_the_source_bit_for_bit() {
    let mut rng = InputRng::with_stream(0x0e1a_c1e5, 2);
    for case in 0..CASES {
        let limit = if case % 3 == 0 { 1.0e-5 } else { 100.0 };
        let (a, b) = (rng.vec3(limit), rng.vec3(limit));
        let k = rng.input(limit);
        let (oa, ob) = (to_vec3(a), to_vec3(b));
        let what = |f: &str| format!("case {case}: {f}({:?}, {:?}, {k:e})", bits3(a), bits3(b));
        assert_eq!(
            bits3(vec::add(a, b)),
            oracle_bits3(oracle::add(oa, ob)),
            "{}",
            what("add")
        );
        assert_eq!(
            bits3(vec::sub(a, b)),
            oracle_bits3(oracle::sub(oa, ob)),
            "{}",
            what("sub")
        );
        assert_eq!(
            bits3(vec::scale(a, k)),
            oracle_bits3(oracle::scale(oa, k)),
            "{}",
            what("scale")
        );
        assert_eq!(
            vec::dot(a, b).to_bits(),
            oracle::dot(oa, ob).to_bits(),
            "{}",
            what("dot")
        );
        assert_eq!(
            bits3(vec::cross(a, b)),
            oracle_bits3(oracle::cross(oa, ob)),
            "{}",
            what("cross")
        );
        assert_eq!(
            bits3(vec::normalize_or(&PinnedLibm, a, b)),
            oracle_bits3(oracle::normalize_or(oa, ob)),
            "{}",
            what("normalize_or")
        );
        assert_eq!(
            vec::finite_or_zero(k).to_bits(),
            oracle::finite_or_zero(k).to_bits(),
            "{}",
            what("finite_or_zero")
        );
    }
}

/// `toward_zero` matches bit for bit wherever the source's result is not zero; where it is zero
/// (whose sign std's `max`/`min` leaves to the target), the port's is `+0.0`.
#[test]
fn toward_zero_matches_the_source_up_to_the_sign_of_zero() {
    let mut rng = InputRng::with_stream(0x0e1a_c1e5, 3);
    let mut zeros = 0usize;
    for case in 0..CASES {
        let value = rng.input(4.0);
        let amount = if case % 2 == 0 {
            rng.input(4.0)
        } else {
            rng.unit() * 4.0
        };
        let got = vec::toward_zero(value, amount);
        let want = oracle::toward_zero(value, amount);
        if want == 0.0 {
            zeros += 1;
            assert_eq!(
                got.to_bits(),
                0,
                "case {case}: toward_zero({value:e}, {amount:e})"
            );
        } else {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "case {case}: toward_zero({value:e}, {amount:e}) [{:#010x}, {:#010x}]",
                value.to_bits(),
                amount.to_bits()
            );
        }
    }
    // Both branches and the stop at zero are exercised.
    assert!(zeros > CASES / 10, "only {zeros} zero results");
}
