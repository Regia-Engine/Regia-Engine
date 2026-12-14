// SPDX-License-Identifier: MPL-2.0
//! Strict goldens for the two `DetMath` providers (spec 142 § 3.6, ADR-14144).
//!
//! Each provider's outputs over a fixed sweep fold, raw bits included (zero sign, NaN payload), into
//! one word per function. The words are locked: every supported target (x86-64, aarch64, any OS)
//! must print the same lines. A provider whose words move is a different provider.

use regia_phys_core::hash::Mix;
use regia_phys_core::{DetMath, PinnedLibm, PortableTrig};

/// Seed of every golden mix: `RGDMGOLD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGDMGOLD");

/// Edge inputs every function sees besides its sweep.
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

/// One locked word per function, in the order `sin, cos, sin_cos, atan2, acos, exp, sqrt`.
fn words(m: &dyn DetMath) -> [u64; 7] {
    let mut out = [0u64; 7];
    let mut fold = |slot: usize, f: &mut dyn FnMut(&mut Mix)| {
        let mut mix = Mix::new_raw(TAG ^ slot as u64);
        f(&mut mix);
        out[slot] = mix.finish();
    };
    fold(0, &mut |mix| {
        sweep(-40.0, 0.0173, 4625).for_each(|x| mix.f32(m.sin(x)))
    });
    fold(1, &mut |mix| {
        sweep(-40.0, 0.0173, 4625).for_each(|x| mix.f32(m.cos(x)))
    });
    fold(2, &mut |mix| {
        sweep(-7.0, 0.00731, 1916).for_each(|x| {
            let (s, c) = m.sin_cos(x);
            mix.f32(s);
            mix.f32(c);
        });
    });
    fold(3, &mut |mix| {
        for y in sweep(-5.0, 0.37, 28) {
            for x in sweep(-5.0, 0.41, 25) {
                mix.f32(m.atan2(y, x));
            }
        }
    });
    fold(4, &mut |mix| {
        sweep(-1.0, 0.000_977, 2048).for_each(|x| mix.f32(m.acos(x)))
    });
    fold(5, &mut |mix| {
        sweep(-110.0, 0.0517, 3965).for_each(|x| mix.f32(m.exp(x)))
    });
    fold(6, &mut |mix| {
        sweep(-1.0, 0.0391, 4000).for_each(|x| mix.f32(m.sqrt(x)))
    });
    out
}

/// Prefix of the report line `cargo xtask det-golden` reads on every leg (`regia_detsim::golden`'s
/// `REPORT_PREFIX`; this crate does not depend on `regia_detsim`).
const REPORT_PREFIX: &str = "regia-det-golden ";

/// The det-golden scenario name of a provider: `det_math_` and its [`DetMath::name`] in snake case.
fn scenario(m: &dyn DetMath) -> String {
    format!("det_math_{}", m.name().replace('-', "_"))
}

/// The provider's seven words folded into one 64-bit run hash, so legs compare one value per provider.
fn run_hash(words: &[u64; 7]) -> u64 {
    let mut mix = Mix::new_raw(TAG);
    words.iter().for_each(|w| mix.u64(*w));
    mix.finish()
}

/// Prints the provider's words (visible with `--nocapture`, so two targets can be compared side by side)
/// and a `regia-det-golden` report line `cargo xtask det-golden` checks across legs (ADR-14219), then
/// checks the words against the locked ones. The line is printed before the check, so a leg whose words
/// moved still reports a hash and the status `diverged`.
fn check(m: &dyn DetMath, locked: [u64; 7]) {
    let got = words(m);
    let line: Vec<String> = got.iter().map(|w| format!("{w:#018x}")).collect();
    println!("det-math-golden {} [{}]", m.name(), line.join(", "));
    let agrees = got == locked;
    println!(
        "{REPORT_PREFIX}{{\"scenario\":\"{}\",\"target\":\"{}-{}\",\"status\":\"{}\",\"hash\":\"{:016x}\",\"agrees_with_reference\":{agrees}}}",
        scenario(m),
        std::env::consts::ARCH,
        std::env::consts::OS,
        if agrees { "ok" } else { "diverged" },
        run_hash(&got),
    );
    assert_eq!(got, locked, "{} moved: [{}]", m.name(), line.join(", "));
}

/// The scenario names are the ones `cargo xtask det-golden` requires on every leg.
#[test]
fn scenario_names_are_the_runner_names() {
    assert_eq!(scenario(&PinnedLibm), "det_math_pinned_libm");
    assert_eq!(scenario(&PortableTrig), "det_math_portable_trig");
}

#[test]
fn pinned_libm_golden() {
    check(&PinnedLibm, PINNED_LIBM);
}

#[test]
fn portable_trig_golden() {
    check(&PortableTrig, PORTABLE_TRIG);
}

/// `sqrt` is the IEEE square root for every provider, so the last word is shared.
#[test]
fn sqrt_word_is_shared() {
    assert_eq!(PINNED_LIBM[6], PORTABLE_TRIG[6]);
}

/// `PinnedLibm` words: `sin, cos, sin_cos, atan2, acos, exp, sqrt`.
const PINNED_LIBM: [u64; 7] = [
    0x6d13_f6ef_8272_8c5f,
    0xb492_fddc_8aac_5edf,
    0xae99_9d1f_e51e_5dd9,
    0xae69_f314_5ab2_cc7f,
    0xd9a6_3f08_9af5_777a,
    0xed93_6b8d_35d8_fffc,
    0xbebc_b61e_e6c9_8388,
];

/// `PortableTrig` words: `sin, cos, sin_cos, atan2, acos, exp, sqrt`.
const PORTABLE_TRIG: [u64; 7] = [
    0xc56c_cf40_89de_020c,
    0x3909_97fc_777a_009f,
    0x1fbe_f1ba_5342_6993,
    0x1e0e_16ad_bead_ee36,
    0xaa06_f7c9_40c8_17a7,
    0x6510_5c33_7f5c_fba7,
    0xbebc_b61e_e6c9_8388,
];
