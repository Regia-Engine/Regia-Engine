// SPDX-License-Identifier: MPL-2.0
//! Bit pins for `math::atan2_libm_canonical` and `math::sqrt_canonical` (ADR-16109).
//!
//! Every table is raw hex in, raw hex out, so a row reads the same in any tool. The test binary has no
//! host-specific input: x86-64 and aarch64 must pass the same tables and print the same
//! `regia-canonical-libm` hash line.

use regia_phys_core::hash::Mix;
use regia_phys_core::{DetMath, LibmBare, MATH_BITS_VERSION, float, math};

/// `0x7fc0_0000`.
const CNAN: u32 = float::CANONICAL_NAN_BITS;
/// `π` rounded to binary32.
const PI: u32 = 0x4049_0fdb;
/// `π/2` rounded to binary32.
const PI_2: u32 = 0x3fc9_0fdb;
/// `π/4` rounded to binary32.
const PI_4: u32 = 0x3f49_0fdb;
/// `3π/4` rounded to binary32.
const PI_3_4: u32 = 0x4016_cbe4;
/// `-π/2`.
const NEG_PI_2: u32 = PI_2 | 0x8000_0000;
/// `-π`.
const NEG_PI: u32 = PI | 0x8000_0000;

/// NaN inputs: each sign, two payloads (quiet with an empty payload and a nonzero one), and the
/// signaling forms.
const NANS: [u32; 6] = [
    0x7fc0_0000,
    0xffc0_0000,
    0x7fc0_1234,
    0xffc0_1234,
    0x7f80_0001,
    0xff80_0001,
];

/// `(y, x, atan2_libm_canonical(y, x))`, all raw bits.
const ATAN2_TABLE: &[(u32, u32, u32)] = &[
    // Signed zeros in `y`: both count as `+0`.
    (0x0000_0000, 0x3f80_0000, 0x0000_0000),
    (0x8000_0000, 0x3f80_0000, 0x0000_0000),
    (0x0000_0000, 0xbf80_0000, PI),
    (0x8000_0000, 0xbf80_0000, PI),
    // Signed zeros in `x`.
    (0x3f80_0000, 0x0000_0000, PI_2),
    (0x3f80_0000, 0x8000_0000, PI_2),
    (0xbf80_0000, 0x0000_0000, NEG_PI_2),
    (0xbf80_0000, 0x8000_0000, NEG_PI_2),
    // Both zero, every sign pair.
    (0x0000_0000, 0x0000_0000, 0x0000_0000),
    (0x0000_0000, 0x8000_0000, 0x0000_0000),
    (0x8000_0000, 0x0000_0000, 0x0000_0000),
    (0x8000_0000, 0x8000_0000, 0x0000_0000),
    // Infinities.
    (0x7f80_0000, 0x7f80_0000, PI_4),
    (0xff80_0000, 0x7f80_0000, PI_4 | 0x8000_0000),
    (0x7f80_0000, 0xff80_0000, PI_3_4),
    (0xff80_0000, 0xff80_0000, PI_3_4 | 0x8000_0000),
    // libm returns one ulp below the rounded `π/2` here; `atan2` gives `0x3fc9_0fdb`.
    (0x7f80_0000, 0x3f80_0000, 0x3fc9_0fda),
    (0xff80_0000, 0xbf80_0000, NEG_PI_2),
    (0x3f80_0000, 0xff80_0000, PI),
    (0xbf80_0000, 0xff80_0000, NEG_PI),
    (0x0000_0000, 0xff80_0000, PI),
    (0x8000_0000, 0xff80_0000, PI),
    (0x8000_0000, 0x7f80_0000, 0x0000_0000),
    // A zero result is `+0`: libm gives `-0` for these.
    (0xbf80_0000, 0x7f80_0000, 0x0000_0000),
    (0x8000_0001, 0x7f7f_ffff, 0x0000_0000),
    // Subnormals.
    (0x0000_0001, 0x3f80_0000, 0x0000_0001),
    (0x8000_0001, 0x3f80_0000, 0x8000_0001),
    (0x0000_0001, 0xbf80_0000, PI),
    (0x8000_0001, 0xbf80_0000, NEG_PI),
    (0x3f80_0000, 0x0000_0001, PI_2),
    (0x007f_ffff, 0x007f_ffff, PI_4),
    (0x0000_0001, 0x0000_0002, 0x3eed_6338),
    // The four quadrants.
    (0x3f80_0000, 0x4000_0000, 0x3eed_6338),
    (0x3f80_0000, 0xc000_0000, 0x402b_6374),
    (0xbf80_0000, 0xc000_0000, 0xc02b_6374),
    (0xbf80_0000, 0x4000_0000, 0xbeed_6338),
    (0x3f80_0000, 0x3f80_0000, PI_4),
    (0xbf80_0000, 0xbf80_0000, PI_3_4 | 0x8000_0000),
];

/// `(y, x, atan2_libm_canonical(y, x), atan2(y, x))`: inputs where libm 0.2.16 `atan2f` is one ulp from
/// the correctly rounded value. The first ten hits of [`scan_one_ulp`] from [`SCAN_SEED`].
const ONE_ULP: &[(u32, u32, u32, u32)] = &[
    (0x49dc_719d, 0xc041_7f60, 0x3fc9_0fe8, 0x3fc9_0fe9),
    (0xbf6d_9912, 0x3db5_3d61, 0xbfbc_e4d8, 0xbfbc_e4d7),
    (0xb880_16f4, 0x36e3_af20, 0xbfba_e654, 0xbfba_e653),
    (0x4826_c92e, 0xc11e_482a, 0x3fc9_11c0, 0x3fc9_11c1),
    (0xc1c0_444d, 0xb710_c2bc, 0xbfc9_0fdd, 0xbfc9_0fde),
    (0xb66a_1944, 0x37a2_cc7b, 0xbe36_1d5d, 0xbe36_1d5c),
    (0x4210_261c, 0x444a_ae28, 0x3d35_f364, 0x3d35_f365),
    (0x4847_f607, 0xc437_f657, 0x3fc9_859c, 0x3fc9_859d),
    (0x38df_a170, 0x3999_8e1c, 0x3eb2_c672, 0x3eb2_c673),
    (0x42e0_2deb, 0xc056_fa22, 0x3fcc_e586, 0x3fcc_e587),
];

/// `(x, sqrt_canonical(x))`, all raw bits.
const SQRT_TABLE: &[(u32, u32)] = &[
    (0x0000_0000, 0x0000_0000),
    (0x8000_0000, 0x0000_0000),
    (0x3f80_0000, 0x3f80_0000),
    (0x4080_0000, 0x4000_0000),
    (0x4000_0000, 0x3fb5_04f3),
    (0x7f80_0000, 0x7f80_0000),
    (0xff80_0000, CNAN),
    (0xbf80_0000, CNAN),
    (0x8000_0001, CNAN),
    (0x0000_0001, 0x1a35_04f3),
    (0x007f_ffff, 0x1fff_ffff),
    (0x7f7f_ffff, 0x5f7f_ffff),
];

/// Seed of the one-ulp scan: `RGCANATN` read little-endian.
const SCAN_SEED: u64 = u64::from_le_bytes(*b"RGCANATN");
/// Seed of the cross-target hash sweep: `RGCANHSH` read little-endian.
const HASH_SEED: u64 = u64::from_le_bytes(*b"RGCANHSH");
/// Draws in the one-ulp scan before it gives up.
const SCAN_DRAWS: u32 = 1 << 21;
/// Pairs in the cross-target hash sweep.
const HASH_PAIRS: u32 = 1 << 16;
/// The hash x86-64 Linux recorded for the sweep; every target must match it.
const EXPECTED_HASH: u64 = 0x4a59_a344_16fe_161b;

/// SplitMix64: a fixed, portable integer stream (no float steps).
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A finite, normal, nonzero `f32` of either sign with `|v|` in `[2^-20, 2^21)`.
    fn normal(&mut self) -> u32 {
        let r = self.next();
        let sign = ((r >> 63) as u32) << 31;
        let exp = 127 - 20 + (r >> 32) as u32 % 41;
        sign | (exp << 23) | (r as u32 & 0x007f_ffff)
    }

    /// Any `f32` bit pattern, with zeros, infinities, NaNs and subnormals drawn often.
    fn any(&mut self) -> u32 {
        let r = self.next();
        match r % 16 {
            0 => [0x0000_0000, 0x8000_0000, 0x7f80_0000, 0xff80_0000][(r >> 8) as usize % 4],
            1 => NANS[(r >> 8) as usize % NANS.len()],
            2 => ((r >> 32) as u32 & 0x8000_0000) | ((r >> 8) as u32 & 0x007f_ffff),
            3 => (r >> 32) as u32,
            _ => self.normal(),
        }
    }
}

fn bits_atan2(y: u32, x: u32) -> u32 {
    math::atan2_libm_canonical(f32::from_bits(y), f32::from_bits(x)).to_bits()
}

fn bits_cr(y: u32, x: u32) -> u32 {
    math::atan2(f32::from_bits(y), f32::from_bits(x)).to_bits()
}

/// The first `want` seeded pairs where the libm-based result differs from the correctly rounded one,
/// with both results, and the largest bit distance seen.
fn scan_one_ulp(want: usize) -> (Vec<(u32, u32, u32, u32)>, u32) {
    let mut rng = SplitMix(SCAN_SEED);
    let mut hits = Vec::new();
    let mut widest = 0;
    for _ in 0..SCAN_DRAWS {
        let (y, x) = (rng.normal(), rng.normal());
        let (ours, cr) = (bits_atan2(y, x), bits_cr(y, x));
        if ours != cr {
            widest = widest.max(ours.abs_diff(cr));
            hits.push((y, x, ours, cr));
            if hits.len() == want {
                break;
            }
        }
    }
    (hits, widest)
}

/// The cross-target hash: both functions over a seeded sweep that mixes ordinary values with zeros,
/// infinities, NaN payloads and subnormals.
fn sweep_hash() -> u64 {
    let mut rng = SplitMix(HASH_SEED);
    let mut mix = Mix::new_raw(HASH_SEED);
    for _ in 0..HASH_PAIRS {
        let (y, x) = (rng.any(), rng.any());
        mix.u64(u64::from(bits_atan2(y, x)));
        mix.u64(u64::from(math::sqrt_canonical(f32::from_bits(x)).to_bits()));
    }
    mix.finish()
}

#[test]
fn atan2_table() {
    for &(y, x, want) in ATAN2_TABLE {
        let got = bits_atan2(y, x);
        assert_eq!(
            got, want,
            "atan2_libm_canonical({y:#010x}, {x:#010x}) = {got:#010x}, want {want:#010x}"
        );
    }
}

#[test]
fn atan2_nan_inputs_are_canonical() {
    let others = [
        0x0000_0000,
        0x8000_0000,
        0x3f80_0000,
        0xbf80_0000,
        0x7f80_0000,
        0xff80_0000,
        0x0000_0001,
    ];
    for nan in NANS {
        for other in others.into_iter().chain(NANS) {
            assert_eq!(
                bits_atan2(nan, other),
                CNAN,
                "atan2_libm_canonical({nan:#010x}, {other:#010x})"
            );
            assert_eq!(
                bits_atan2(other, nan),
                CNAN,
                "atan2_libm_canonical({other:#010x}, {nan:#010x})"
            );
        }
    }
}

/// The ten pinned inputs still differ by exactly one ulp, and the libm side is libm's own bits.
#[test]
fn atan2_one_ulp_rows() {
    assert_eq!(ONE_ULP.len(), 10);
    for &(y, x, libm_bits, cr_bits) in ONE_ULP {
        assert_eq!(
            bits_atan2(y, x),
            libm_bits,
            "atan2_libm_canonical({y:#010x}, {x:#010x})"
        );
        assert_eq!(bits_cr(y, x), cr_bits, "atan2({y:#010x}, {x:#010x})");
        assert_eq!(
            libm_bits.abs_diff(cr_bits),
            1,
            "({y:#010x}, {x:#010x}) is not a one-ulp row"
        );
        let bare = math::atan2_libm(f32::from_bits(y), f32::from_bits(x)).to_bits();
        assert_eq!(bare, libm_bits, "nonzero finite inputs keep libm's bits");
    }
}

/// The seeded scan finds the pinned rows first, and never a distance over one ulp.
#[test]
fn atan2_one_ulp_scan_is_reproducible() {
    let (hits, widest) = scan_one_ulp(ONE_ULP.len());
    assert_eq!(
        widest, 1,
        "libm atan2f was more than one ulp off on a scanned input"
    );
    assert_eq!(hits, ONE_ULP, "the scan's first hits moved");
}

/// `LibmBare`'s `atan2` already folds zeros on the way in and zeros and NaNs on the way out, so it is the
/// same function: a caller that wants this flavour through `DetMath` selects `LibmBare`.
#[test]
fn libm_bare_atan2_is_the_same_function() {
    let mut rng = SplitMix(SCAN_SEED ^ HASH_SEED);
    let table = ATAN2_TABLE.iter().map(|&(y, x, _)| (y, x));
    let drawn = core::iter::repeat_with(move || (rng.any(), rng.any())).take(1 << 15);
    for (y, x) in table.chain(drawn) {
        let via_trait = LibmBare.atan2(f32::from_bits(y), f32::from_bits(x)).to_bits();
        assert_eq!(
            via_trait,
            bits_atan2(y, x),
            "LibmBare.atan2({y:#010x}, {x:#010x})"
        );
    }
}

#[test]
fn sqrt_table() {
    for &(x, want) in SQRT_TABLE {
        let got = math::sqrt_canonical(f32::from_bits(x)).to_bits();
        assert_eq!(
            got, want,
            "sqrt_canonical({x:#010x}) = {got:#010x}, want {want:#010x}"
        );
    }
    for nan in NANS {
        assert_eq!(
            math::sqrt_canonical(f32::from_bits(nan)).to_bits(),
            CNAN,
            "sqrt_canonical({nan:#010x})"
        );
    }
}

/// `sqrt_canonical` differs from `math::sqrt` only at `-0`; the old functions keep their bits.
#[test]
fn sqrt_canonical_moves_only_negative_zero() {
    assert_eq!(
        math::sqrt(-0.0).to_bits(),
        0x8000_0000,
        "math::sqrt(-0) must stay -0"
    );
    let mut rng = SplitMix(HASH_SEED ^ 0x5157);
    let drawn = core::iter::repeat_with(move || rng.any()).take(1 << 15);
    for x in SQRT_TABLE.iter().map(|&(x, _)| x).chain(NANS).chain(drawn) {
        let (ours, old) = (
            math::sqrt_canonical(f32::from_bits(x)).to_bits(),
            math::sqrt(f32::from_bits(x)).to_bits(),
        );
        if x == 0x8000_0000 {
            assert_eq!((ours, old), (0, 0x8000_0000));
        } else {
            assert_eq!(ours, old, "sqrt_canonical({x:#010x}) differs from math::sqrt");
        }
    }
}

/// The new functions add no math version.
#[test]
fn math_bits_version_is_unchanged() {
    assert_eq!(MATH_BITS_VERSION, 2);
}

/// Prints a report line and checks the sweep hash. Run with `--nocapture` on each target and compare.
#[test]
fn cross_target_hash() {
    let hash = sweep_hash();
    println!(
        "regia-canonical-libm {{\"target\":\"{}-{}\",\"pairs\":{HASH_PAIRS},\"hash\":\"{hash:016x}\",\"expected\":\"{EXPECTED_HASH:016x}\"}}",
        std::env::consts::ARCH,
        std::env::consts::OS,
    );
    assert_eq!(
        hash, EXPECTED_HASH,
        "the canonical libm sweep hash moved on this target"
    );
}

/// Prints the one-ulp rows in table syntax (`cargo test ... -- --ignored --nocapture dump`), for
/// re-deriving [`ONE_ULP`] after a deliberate seed change.
#[test]
#[ignore = "prints the scan rows; not a check"]
fn dump_one_ulp_rows() {
    let (hits, widest) = scan_one_ulp(10);
    println!("widest {widest}");
    for (y, x, a, b) in hits {
        println!("    ({y:#010x}, {x:#010x}, {a:#010x}, {b:#010x}),");
    }
    for &(y, x, _) in ATAN2_TABLE {
        println!("    atan2 ({y:#010x}, {x:#010x}, {:#010x}),", bits_atan2(y, x));
    }
    for &(x, _) in SQRT_TABLE {
        println!(
            "    sqrt ({x:#010x}, {:#010x}),",
            math::sqrt_canonical(f32::from_bits(x)).to_bits()
        );
    }
}
