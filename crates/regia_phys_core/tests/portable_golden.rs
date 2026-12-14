// SPDX-License-Identifier: MPL-2.0
//! Strict goldens for the plain-arithmetic helpers in `regia_phys_core::portable` and
//! `portable::vec` (ADR-14205).
//!
//! Each function's outputs over a fixed sweep fold, raw bits included (zero sign), into one word. The
//! words are locked: every supported target (x86-64, aarch64, any OS) must print the same line.
//!
//! A NaN result folds as the canonical NaN. IEEE 754 leaves the sign and payload of a NaN produced by
//! arithmetic to the hardware (x86-64 makes `inf - inf` negative, aarch64 positive), so only "is NaN"
//! is a cross-target fact; every other result is compared bit for bit.

use regia_phys_core::PinnedLibm;
use regia_phys_core::hash::Mix;
use regia_phys_core::portable::{self, vec};

/// Seed of every golden mix: `RGPTGOLD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGPTGOLD");

/// Edge inputs every scalar function sees besides its sweep.
const EDGES: [f32; 14] = [
    0.0,
    -0.0,
    1.0,
    -1.0,
    f32::MIN_POSITIVE,
    -f32::MIN_POSITIVE,
    1.0e-40,
    -1.0e-40,
    f32::MAX,
    f32::MIN,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NAN,
    3.0e5,
];

/// `n` evenly spaced points from `lo` with step `step`, then the edges.
fn sweep(lo: f32, step: f32, n: u32) -> impl Iterator<Item = f32> {
    (0..n).map(move |i| lo + (i as f32) * step).chain(EDGES)
}

/// Folds `x`, with any NaN replaced by the canonical one.
fn put(mix: &mut Mix, x: f32) {
    mix.f32(if x.is_nan() { f32::NAN } else { x });
}

fn put3(mix: &mut Mix, v: [f32; 3]) {
    v.into_iter().for_each(|x| put(mix, x));
}

/// The vectors the vector helpers see: components drawn from a sweep (edges included) in three
/// different strides, so every edge meets every kind of neighbour.
fn vectors() -> Vec<[f32; 3]> {
    let vals: Vec<f32> = sweep(-3.0, 0.0731, 82).collect();
    let n = vals.len();
    (0..n * 3)
        .map(|i| [vals[i % n], vals[(i * 7 + 3) % n], vals[(i * 13 + 5) % n]])
        .collect()
}

/// One locked word per function group, in the order `sin_cos_small, sin_cos_elevation,
/// sin_cos_angle, exp_neg, add/sub/scale, dot/cross, normalize_or, toward_zero/finite_or_zero`.
fn words() -> [u64; 8] {
    let mut out = [0u64; 8];
    let mut fold = |slot: usize, f: &mut dyn FnMut(&mut Mix)| {
        let mut mix = Mix::new_raw(TAG ^ slot as u64);
        f(&mut mix);
        out[slot] = mix.finish();
    };
    let pair = |mix: &mut Mix, (s, c): (f32, f32)| {
        put(mix, s);
        put(mix, c);
    };
    fold(0, &mut |mix| {
        sweep(-0.7, 0.000_731, 1916).for_each(|x| pair(mix, portable::sin_cos_small(x)))
    });
    fold(1, &mut |mix| {
        sweep(-2.0, 0.001_97, 2031).for_each(|x| pair(mix, portable::sin_cos_elevation(x)))
    });
    fold(2, &mut |mix| {
        sweep(-40.0, 0.0173, 4625).for_each(|x| pair(mix, portable::sin_cos_angle(x)))
    });
    fold(3, &mut |mix| {
        sweep(-1.0, 0.00817, 3913).for_each(|x| put(mix, portable::exp_neg(x)))
    });
    let vs = vectors();
    let pairs = || vs.iter().zip(vs.iter().rev().cycle().skip(17));
    fold(4, &mut |mix| {
        for (&a, &b) in pairs() {
            put3(mix, vec::add(a, b));
            put3(mix, vec::sub(a, b));
            put3(mix, vec::scale(a, b[1]));
        }
    });
    fold(5, &mut |mix| {
        for (&a, &b) in pairs() {
            put(mix, vec::dot(a, b));
            put3(mix, vec::cross(a, b));
        }
    });
    fold(6, &mut |mix| {
        let fallback = [-0.0, 0.0, 1.0];
        for (&a, &b) in pairs() {
            put3(mix, vec::normalize_or(&PinnedLibm, a, fallback));
            put3(mix, vec::normalize_or(&PinnedLibm, vec::scale(a, 1.0e-6), b));
        }
    });
    fold(7, &mut |mix| {
        for value in sweep(-4.0, 0.0517, 155) {
            for amount in sweep(-1.0, 0.193, 21) {
                put(mix, vec::toward_zero(value, amount));
            }
            put(mix, vec::finite_or_zero(value));
        }
    });
    out
}

/// Prints the words as one report line (visible with `--nocapture`, so two targets can be compared
/// side by side) and checks them against the locked ones.
#[test]
fn portable_helpers_golden() {
    let got = words();
    let line: Vec<String> = got.iter().map(|w| format!("{w:#018x}")).collect();
    println!("portable-golden [{}]", line.join(", "));
    assert_eq!(got, LOCKED, "portable helpers moved: [{}]", line.join(", "));
}

/// Locked words: `sin_cos_small, sin_cos_elevation, sin_cos_angle, exp_neg, add/sub/scale,
/// dot/cross, normalize_or, toward_zero/finite_or_zero`.
const LOCKED: [u64; 8] = [
    0x99e8_41ae_296a_bfa3,
    0x90e6_5c60_90d8_2407,
    0xc1e4_26e2_4b89_6948,
    0x818a_db65_622f_7a00,
    0xeb0e_7f4d_94ed_23d4,
    0x7b6b_77dd_fa7c_e2bd,
    0x8765_8e00_c18a_d70d,
    0xacab_ff53_4d33_ea40,
];
