// SPDX-License-Identifier: MPL-2.0

//! C7: decimal number tokens through the production map parser, bit for bit.
//!
//! Pins that `regia_world_geom::compat::pack::parse_map_json` turns every decimal token into the
//! correctly rounded `f64` that `str::parse` gives, so the partner game's data files load to the same
//! bits in every build graph (serde_json with `float_roundtrip`). The tokens are synthetic: the
//! 17 to 19 digit decimals where a fast-path parser rounds wrong, then seeded edge tokens (zero,
//! negative zero, subnormals, the largest finite values, and out-of-range tokens, which the parser
//! must reject rather than turn into infinity). A failure is a Regia bug. Changing an expected value
//! is a product decision under ADR-14832 and needs a version bump.

use regia_world_geom::compat::pack::parse_map_json;

/// `token` through the production parser, as the `f64` bits a map loader reads.
fn parsed_bits(token: &str) -> Option<u64> {
    parse_map_json(token).ok()?.as_f64().map(f64::to_bits)
}

/// The contract for one token: a finite correctly rounded value parses to the same bits, and a
/// token that rounds to infinity is rejected.
fn assert_token(token: &str) {
    let want: f64 = token.parse().expect("generated tokens are valid decimals");
    if want.is_finite() {
        assert_eq!(
            parsed_bits(token),
            Some(want.to_bits()),
            "token {token}: production parse differs from the correctly rounded value"
        );
    } else {
        assert!(
            parse_map_json(token).is_err(),
            "token {token} overflows and must be rejected"
        );
    }
}

#[test]
fn float_token_roundtrip() {
    // Pseudo-random 17 to 19 digit decimals: the class where a fast-path parse rounds wrong.
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut n = 0u32;
    for _ in 0..200_000 {
        let a = next() % 10_000_000_000_000_000_000;
        let e = (next() % 40) as i32 - 20;
        let t = format!("{a}e{e}");
        assert_token(&t);
        n += 1;
    }
    assert_eq!(n, 200_000);
}

/// A small deterministic generator (SplitMix64), the one the crate's other tests use.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Fixed edge tokens: signed zeros, the subnormal range, the largest finite values, round-half
/// cases at the f32 grid the loaders narrow to, and tokens past the finite range.
const EDGE_TOKENS: [&str; 22] = [
    "0",
    "-0",
    "0.0",
    "-0.0",
    "0e0",
    "-0e-400",
    "5e-324",
    "-5e-324",
    "2.4703282292062327e-324",
    "2.2250738585072011e-308",
    "2.2250738585072014e-308",
    "4.9406564584124654e-324",
    "1.7976931348623157e308",
    "-1.7976931348623157e308",
    "1.7976931348623158e308",
    "1.7976931348623159e308",
    "1e309",
    "-1e400",
    "1.0000002980232239",
    "3.4028235677973366e38",
    "1.401298464324817e-45",
    "123456789012345678901234567890e-10",
];

#[test]
fn float_token_roundtrip_edges() {
    for token in EDGE_TOKENS {
        assert_token(token);
    }
    // Negative zero keeps its sign through the parser.
    assert_eq!(parsed_bits("-0.0"), Some(0x8000_0000_0000_0000));
    assert_eq!(parsed_bits("1.0000002980232239"), Some(0x3ff0_0000_5000_0000));

    // Seeded tokens over the whole exponent range, both signs, 1 to 20 digits.
    let mut rng = Rng(0x00c7_f10a_7000_0001);
    for _ in 0..100_000 {
        let digits = 1 + (rng.next() % 20) as u32;
        let mantissa = rng.next() % 10u64.pow(digits.min(19));
        let exponent = (rng.next() % 660) as i32 - 345;
        let sign = if rng.next() & 1 == 0 { "" } else { "-" };
        let token = if rng.next().is_multiple_of(4) {
            let split = (mantissa.to_string().len() / 2).max(1);
            let text = mantissa.to_string();
            let (head, tail) = text.split_at(split.min(text.len()));
            if tail.is_empty() {
                format!("{sign}{head}.0e{exponent}")
            } else {
                format!("{sign}{head}.{tail}e{exponent}")
            }
        } else {
            format!("{sign}{mantissa}e{exponent}")
        };
        assert_token(&token);
    }
}
