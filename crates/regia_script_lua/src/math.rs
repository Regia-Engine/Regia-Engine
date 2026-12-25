// SPDX-License-Identifier: MPL-2.0
//! Deterministic `math` table functions for sandboxed Lua states (ADR-16466).
//!
//! Lua 5.1's standard `math` library calls the platform C library (`sin`, `cos`, `atan2`, `exp`,
//! `log`, `pow`, and the hyperbolic/inverse functions), whose last bit differs between glibc,
//! Apple libm, MSVCRT and Bionic, and whose NaN results carry target-dependent sign/payload bits.
//! Replacing those entries on the `math` table with [`regia_phys_core::math`] (pure-Rust `libm`
//! 0.2.16, pinned in the workspace) and folding NaN results to
//! [`regia_phys_core::float::CANONICAL_NAN_BITS_F64`] gives every mod the same 64-bit IEEE
//! results on x86-64, Apple Silicon, Windows and Android.
//!
//! Lua 5.1's `^` bytecode (`OP_POW`) calls C `pow` inside the VM without consulting `math.pow`,
//! so mods that require cross-target bit equality should call `math.pow(x, y)` instead of `x ^ y`.

use mlua::{Lua, Table};
use regia_phys_core::float::CANONICAL_NAN_BITS_F64;
use regia_phys_core::math;

/// Folds any NaN to the canonical quiet NaN so x86-64 and aarch64 see one bit pattern for
/// out-of-domain results such as `math.acos(2)` or `math.sqrt(-1)`. Finite signed zeros stay
/// untouched to preserve IEEE/Lua signs (for example `math.sin(-0.0)`).
#[inline]
fn canonical_nan(value: f64) -> f64 {
    if value.is_nan() {
        f64::from_bits(CANONICAL_NAN_BITS_F64)
    } else {
        value
    }
}

/// Unary pinned math function signature.
type UnaryFn = fn(f64) -> f64;
/// Binary pinned math function signature.
type BinaryFn = fn(f64, f64) -> f64;

/// Replaces every platform-libm transcendental (and NaN-producing `sqrt` / `fmod`) on Lua's
/// `math` table with the pinned pure-Rust [`regia_phys_core::math`] implementation.
pub(crate) fn install(lua: &Lua, table: &Table) -> mlua::Result<()> {
    let unary: [(&str, UnaryFn); 13] = [
        ("sin", math::sin_f64),
        ("cos", math::cos_f64),
        ("tan", math::tan_f64),
        ("asin", math::asin_f64),
        ("acos", math::acos_f64),
        ("atan", math::atan_f64),
        ("sinh", math::sinh_f64),
        ("cosh", math::cosh_f64),
        ("tanh", math::tanh_f64),
        ("exp", math::exp_f64),
        ("log", math::ln_f64),
        ("log10", math::log10_f64),
        ("sqrt", math::sqrt_f64),
    ];
    for (name, func) in unary {
        table.raw_set(
            name,
            lua.create_function(move |_, x: f64| Ok(canonical_nan(func(x))))?,
        )?;
    }

    let binary: [(&str, BinaryFn); 3] = [
        ("atan2", math::atan2_f64),
        ("pow", math::powf_f64),
        ("fmod", |x, y| x % y),
    ];
    for (name, func) in binary {
        table.raw_set(
            name,
            lua.create_function(move |_, (x, y): (f64, f64)| Ok(canonical_nan(func(x, y))))?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{self, LuaLimits};

    fn eval_f64(expr: &str) -> f64 {
        let sb = sandbox::new_state(&LuaLimits::default()).expect("sandbox");
        sb.budget.begin(100_000);
        sb.lua.load(expr).eval::<f64>().expect("eval")
    }

    #[test]
    fn lua_math_matches_pinned_libm_bits() {
        let cases: [(&str, f64); 16] = [
            (
                "return math.sin(1.2345678901234567)",
                math::sin_f64(1.2345678901234567),
            ),
            (
                "return math.cos(1.2345678901234567)",
                math::cos_f64(1.2345678901234567),
            ),
            (
                "return math.tan(0.9876543210987654)",
                math::tan_f64(0.9876543210987654),
            ),
            (
                "return math.asin(0.6543210987654321)",
                math::asin_f64(0.6543210987654321),
            ),
            (
                "return math.acos(0.6543210987654321)",
                math::acos_f64(0.6543210987654321),
            ),
            (
                "return math.atan(2.618281828459045)",
                math::atan_f64(2.618281828459045),
            ),
            ("return math.atan2(-3.5, 2.25)", math::atan2_f64(-3.5, 2.25)),
            ("return math.sinh(1.75)", math::sinh_f64(1.75)),
            ("return math.cosh(1.75)", math::cosh_f64(1.75)),
            ("return math.tanh(1.75)", math::tanh_f64(1.75)),
            ("return math.exp(2.3456789)", math::exp_f64(2.3456789)),
            ("return math.log(42.125)", math::ln_f64(42.125)),
            ("return math.log10(42.125)", math::log10_f64(42.125)),
            (
                "return math.pow(2.618281828459045, 3.241592653589793)",
                math::powf_f64(2.618281828459045, 3.241592653589793),
            ),
            ("return math.sqrt(7.5)", math::sqrt_f64(7.5)),
            ("return math.fmod(17.5, 3.25)", 17.5_f64 % 3.25_f64),
        ];
        for (expr, expected) in cases {
            let got = eval_f64(expr);
            assert_eq!(
                got.to_bits(),
                expected.to_bits(),
                "{expr}: got {:#018x} ({got}), expected {:#018x} ({expected})",
                got.to_bits(),
                expected.to_bits()
            );
        }
    }

    #[test]
    fn lua_math_domain_errors_return_canonical_nan_bits() {
        for expr in [
            "return math.sqrt(-1)",
            "return math.acos(2)",
            "return math.asin(-2)",
            "return math.log(-1)",
            "return math.log10(-1)",
            "return math.pow(-2, 0.5)",
            "return math.fmod(1, 0)",
        ] {
            let got = eval_f64(expr);
            assert_eq!(
                got.to_bits(),
                CANONICAL_NAN_BITS_F64,
                "{expr}: expected canonical NaN bits, got {:#018x}",
                got.to_bits()
            );
        }
    }

    #[test]
    fn lua_math_accepts_numeric_strings_and_rejects_bad_types() {
        let got = eval_f64(r#"return math.sin("1.5")"#);
        assert_eq!(got.to_bits(), math::sin_f64(1.5).to_bits());
        let sb = sandbox::new_state(&LuaLimits::default()).expect("sandbox");
        sb.budget.begin(100_000);
        assert!(
            sb.lua
                .load(r#"return math.sin("not_a_number")"#)
                .eval::<f64>()
                .is_err()
        );
        assert!(sb.lua.load("return math.atan2(1)").eval::<f64>().is_err());
    }

    #[test]
    fn lua_math_digest_is_pinned_across_targets() {
        let sb = sandbox::new_state(&LuaLimits::default()).expect("sandbox");
        sb.budget.begin(1_000_000);
        let values: Vec<f64> = sb
            .lua
            .load(
                r#"
                local out = {}
                for i = 1, 32 do
                    local x = (i - 16.5) * 0.37
                    local y = (i - 8.25) * 0.19
                    out[#out + 1] = math.sin(x)
                    out[#out + 1] = math.cos(x)
                    out[#out + 1] = math.tan(x)
                    out[#out + 1] = math.atan(x)
                    out[#out + 1] = math.atan2(y, x)
                    out[#out + 1] = math.exp(y * 0.5)
                    out[#out + 1] = math.log(math.abs(x) + 0.1)
                    out[#out + 1] = math.log10(math.abs(y) + 0.1)
                    out[#out + 1] = math.pow(math.abs(x) + 0.25, y * 0.25)
                    out[#out + 1] = math.sinh(y * 0.5)
                    out[#out + 1] = math.cosh(y * 0.5)
                    out[#out + 1] = math.tanh(x * 0.5)
                    out[#out + 1] = math.asin(math.max(-1, math.min(1, y * 0.1)))
                    out[#out + 1] = math.acos(math.max(-1, math.min(1, y * 0.1)))
                    out[#out + 1] = math.sqrt(math.abs(x) + 0.1)
                end
                return out
                "#,
            )
            .eval()
            .expect("eval table");
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        for v in values {
            for b in v.to_bits().to_le_bytes() {
                digest ^= u64::from(b);
                digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        // Compute the same digest in Rust from `regia_phys_core::math` directly so the test
        // pins Lua's `math` table to the workspace's pure-Rust libm 0.2.16 bit for bit.
        let mut expected = 0xcbf2_9ce4_8422_2325_u64;
        for i in 1..=32 {
            let x = (f64::from(i) - 16.5) * 0.37;
            let y = (f64::from(i) - 8.25) * 0.19;
            for v in [
                math::sin_f64(x),
                math::cos_f64(x),
                math::tan_f64(x),
                math::atan_f64(x),
                math::atan2_f64(y, x),
                math::exp_f64(y * 0.5),
                math::ln_f64(x.abs() + 0.1),
                math::log10_f64(y.abs() + 0.1),
                math::powf_f64(x.abs() + 0.25, y * 0.25),
                math::sinh_f64(y * 0.5),
                math::cosh_f64(y * 0.5),
                math::tanh_f64(x * 0.5),
                math::asin_f64((y * 0.1).clamp(-1.0, 1.0)),
                math::acos_f64((y * 0.1).clamp(-1.0, 1.0)),
                math::sqrt_f64(x.abs() + 0.1),
            ] {
                for b in canonical_nan(v).to_bits().to_le_bytes() {
                    expected ^= u64::from(b);
                    expected = expected.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        /// Cross-target FNV-1a digest of the 15 pinned `math.*` functions over 32 inputs
        /// (identical on x86-64 Linux, Apple Silicon macOS, Windows and Android; ADR-16466).
        const PINNED_LUA_MATH_DIGEST: u64 = 0x492e_869b_4e70_ed48;
        assert_eq!(
            digest, expected,
            "Lua math digest 0x{digest:016x} != pinned libm digest 0x{expected:016x}"
        );
        assert_eq!(
            digest, PINNED_LUA_MATH_DIGEST,
            "Lua math digest 0x{digest:016x} != pinned constant 0x{PINNED_LUA_MATH_DIGEST:016x}"
        );
    }
}
