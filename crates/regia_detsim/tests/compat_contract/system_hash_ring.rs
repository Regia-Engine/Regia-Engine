// SPDX-License-Identifier: MPL-2.0
//! C4 `system_hash_ring`: `regia_detsim::hash` against the oracle copy in `tests/oracle/system_ring.rs`.
//!
//! Pins the per-system desync vector a partner game sends over the wire and writes to its logs: the
//! mixer (seed, word step, finish, byte folding, the hashing serializer), the canonical float bits,
//! the ring's capacity, rewind and window rules, the divergence join and its log lines, the row-line
//! format and the injection-plan parse. Every comparison runs on seeded inputs.
//!
//! The divergence join is compared on rows with unique ticks per side: on duplicate ticks Regia's
//! join groups the rows and reports the extras as unmatched (ADR-8724), where the oracle takes the
//! first match. The unmatched list is checked empty here.
//!
//! A failure is a Regia bug. Re-baselining is a product decision under ADR-14832 and needs a version bump.

// The oracle stays a verbatim copy: lints that would ask for a rewrite are allowed here, and items
// the contract does not call are not dead code to remove.
#[path = "../oracle/system_ring.rs"]
#[allow(
    dead_code,
    clippy::manual_is_multiple_of,
    clippy::needless_range_loop,
    clippy::new_without_default
)]
mod oracle;

use std::collections::BTreeMap;

use regia_detsim::golden::scenarios::SplitMix64;
use regia_detsim::hash::{self, Mix, SystemFold, SystemHashes, SystemLogArm, SystemRing, Systems, TraceRow};
use serde::Serialize;

const N: usize = oracle::SYSTEM_COUNT;
const SYSTEMS: Systems<N> = Systems::new(oracle::SYSTEM_NAMES);
const CASES: usize = 100_000;

fn to_oracle(hashes: &SystemHashes<N>) -> oracle::SystemHashes {
    oracle::SystemHashes { words: hashes.words }
}

fn row_to_oracle(row: &TraceRow<N>) -> oracle::TraceRow {
    oracle::TraceRow {
        tick: row.tick,
        hashes: to_oracle(&row.hashes),
    }
}

fn rows_to_oracle(rows: &[TraceRow<N>]) -> Vec<oracle::TraceRow> {
    rows.iter().map(row_to_oracle).collect()
}

/// A word that is often equal between two draws (so reports see agreeing ticks) and otherwise
/// arbitrary.
fn word(rng: &mut SplitMix64) -> u64 {
    match rng.next_u64() % 4 {
        0 => 0,
        1 => rng.next_u64() % 4,
        _ => rng.next_u64(),
    }
}

fn hashes(rng: &mut SplitMix64) -> SystemHashes<N> {
    SystemHashes {
        words: std::array::from_fn(|_| word(rng)),
    }
}

/// Edge-case `f32` bit patterns: both zeros, subnormals, the normal limits, infinities and NaNs
/// with assorted signs and payloads.
const F32_EDGES: [u32; 16] = [
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x8000_0001,
    0x007f_ffff,
    0x807f_ffff,
    0x0080_0000,
    0x7f7f_ffff,
    0xff7f_ffff,
    0x7f80_0000,
    0xff80_0000,
    0x7f80_0001,
    0x7fc0_0000,
    0x7fc0_0001,
    0xffa0_1234,
    0xffff_ffff,
];

const F64_EDGES: [u64; 12] = [
    0x0000_0000_0000_0000,
    0x8000_0000_0000_0000,
    0x0000_0000_0000_0001,
    0x800f_ffff_ffff_ffff,
    0x0010_0000_0000_0000,
    0x7fef_ffff_ffff_ffff,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0x7ff0_0000_0000_0001,
    0x7ff8_0000_0000_0000,
    0xfff8_0000_dead_beef,
    0xffff_ffff_ffff_ffff,
];

/// A draw that lands on an edge pattern one time in eight and on arbitrary bits otherwise.
fn f32_bits(rng: &mut SplitMix64) -> u32 {
    let r = rng.next_u64();
    if r.is_multiple_of(8) {
        F32_EDGES[(r >> 8) as usize % F32_EDGES.len()]
    } else {
        (r >> 16) as u32
    }
}

fn f64_bits(rng: &mut SplitMix64) -> u64 {
    let r = rng.next_u64();
    if r.is_multiple_of(8) {
        F64_EDGES[(r >> 8) as usize % F64_EDGES.len()]
    } else {
        rng.next_u64()
    }
}

#[test]
fn system_hash_ring_matches_oracle() {
    let mut rng = SplitMix64::new(0xc4_0001);
    let mut ring = SystemRing::<N>::new();
    let mut want = oracle::SystemRing::new();
    let mut tick = 0u64;
    for case in 0..CASES {
        // Mostly forward steps, with rewinds and an occasional jump, so the ring fills, scrolls
        // and trims its tail.
        tick = match rng.next_u64() % 16 {
            0 => tick.saturating_sub(rng.next_u64() % 300),
            1 => tick + 1 + rng.next_u64() % 40,
            _ => tick + 1,
        };
        let h = hashes(&mut rng);
        ring.push(tick, h);
        want.push(tick, to_oracle(&h));
        assert_eq!(ring.len(), want.len(), "len after case {case}");
        assert_eq!(ring.is_empty(), want.is_empty());
        let to = match rng.next_u64() % 4 {
            0 => rng.next_u64(),
            _ => tick.saturating_sub(rng.next_u64() % 260),
        };
        let count = (rng.next_u64() % 300) as usize;
        let got = ring.window(to, count);
        assert_eq!(
            rows_to_oracle(&got),
            want.window(to, count),
            "window({to}, {count}) after case {case}"
        );
    }
    assert_eq!(hash::RING_TICKS, oracle::RING_TICKS);
    assert_eq!(hash::MAX_TRACE_ROWS, oracle::MAX_TRACE_ROWS);
}

#[test]
fn canonical_bits_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_0002);
    for bits in F32_EDGES {
        let v = f32::from_bits(bits);
        assert_eq!(
            hash::canonical_f32_bits(v),
            oracle::canonical_f32_bits(v),
            "{bits:08x}"
        );
    }
    for bits in F64_EDGES {
        let v = f64::from_bits(bits);
        assert_eq!(
            hash::canonical_f64_bits(v),
            oracle::canonical_f64_bits(v),
            "{bits:016x}"
        );
    }
    for _ in 0..CASES {
        let a = f32::from_bits(f32_bits(&mut rng));
        assert_eq!(
            hash::canonical_f32_bits(a),
            oracle::canonical_f32_bits(a),
            "{:08x}",
            a.to_bits()
        );
        let b = f64::from_bits(f64_bits(&mut rng));
        assert_eq!(
            hash::canonical_f64_bits(b),
            oracle::canonical_f64_bits(b),
            "{:016x}",
            b.to_bits()
        );
    }
}

#[test]
fn mix_words_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_0003);
    for case in 0..CASES {
        let tag = match case % 3 {
            0 => (case % 14) as u64,
            _ => rng.next_u64(),
        };
        let mut got = Mix::new(tag);
        let mut want = oracle::Mix::new(tag);
        for _ in 0..1 + rng.next_u64() % 6 {
            match rng.next_u64() % 4 {
                0 => {
                    let v = rng.next_u64();
                    got.u64(v);
                    want.u64(v);
                }
                1 => {
                    let v = f32::from_bits(f32_bits(&mut rng));
                    got.f32(v);
                    want.f32(v);
                }
                2 => {
                    let v = f64::from_bits(f64_bits(&mut rng));
                    // The oracle folds an `f64` only through its serializer.
                    got.f64(v);
                    want.fold(&v);
                }
                _ => {
                    let len = (rng.next_u64() % 24) as usize;
                    let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
                    got.bytes(&bytes);
                    want.bytes(&bytes);
                }
            }
        }
        assert_eq!(got.finish(), want.finish(), "case {case}");
    }
}

/// Every serde shape the hashing serializer handles.
#[derive(Serialize)]
struct Shapes {
    flag: bool,
    small: (i8, i16, i32, i64, i128),
    unsigned: (u8, u16, u32, u64, u128),
    floats: (f32, f64),
    letter: char,
    name: String,
    #[serde(with = "serde_bytes_shim")]
    blob: Vec<u8>,
    maybe: Option<u32>,
    nothing: Option<f32>,
    unit: (),
    marker: Marker,
    wrapped: Wrapped,
    kinds: Vec<Kind>,
    pair: Pair,
    table: BTreeMap<u16, f32>,
    fixed: [f32; 3],
    #[serde(skip)]
    _skipped: u64,
}

/// `Vec<u8>` through `serialize_bytes` (serde's default for a `Vec<u8>` is a sequence).
mod serde_bytes_shim {
    pub fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }
}

#[derive(Serialize)]
struct Marker;

#[derive(Serialize)]
struct Wrapped(f32);

#[derive(Serialize)]
struct Pair(u32, f32);

#[derive(Serialize)]
enum Kind {
    Plain,
    Newtype(i32),
    Tuple(u8, f32),
    Record { a: u16, b: Option<f64> },
}

fn shapes(rng: &mut SplitMix64) -> Shapes {
    let r = rng.next_u64();
    Shapes {
        flag: r & 1 == 1,
        small: (
            r as i8,
            (r >> 8) as i16,
            (r >> 16) as i32,
            rng.next_u64() as i64,
            ((rng.next_u64() as i128) << 64) | rng.next_u64() as i128,
        ),
        unsigned: (
            r as u8,
            (r >> 8) as u16,
            (r >> 16) as u32,
            rng.next_u64(),
            ((rng.next_u64() as u128) << 64) | rng.next_u64() as u128,
        ),
        floats: (f32::from_bits(f32_bits(rng)), f64::from_bits(f64_bits(rng))),
        letter: char::from_u32((rng.next_u64() % 0xd000) as u32).unwrap_or('x'),
        name: (0..rng.next_u64() % 12)
            .map(|i| char::from(b'a' + (i as u8 % 26)))
            .collect(),
        blob: (0..rng.next_u64() % 20).map(|i| i as u8).collect(),
        maybe: (r & 2 == 2).then_some((r >> 32) as u32),
        nothing: None,
        unit: (),
        marker: Marker,
        wrapped: Wrapped(f32::from_bits(f32_bits(rng))),
        kinds: (0..rng.next_u64() % 5)
            .map(|i| match (i + r) % 4 {
                0 => Kind::Plain,
                1 => Kind::Newtype(rng.next_u64() as i32),
                2 => Kind::Tuple(rng.next_u64() as u8, f32::from_bits(f32_bits(rng))),
                _ => Kind::Record {
                    a: rng.next_u64() as u16,
                    b: (r & 4 == 4).then(|| f64::from_bits(f64_bits(rng))),
                },
            })
            .collect(),
        pair: Pair(rng.next_u64() as u32, f32::from_bits(f32_bits(rng))),
        table: (0..rng.next_u64() % 4)
            .map(|_| (rng.next_u64() as u16, f32::from_bits(f32_bits(rng))))
            .collect(),
        fixed: std::array::from_fn(|_| f32::from_bits(f32_bits(rng))),
        _skipped: rng.next_u64(),
    }
}

#[test]
fn serde_fold_matches_oracle() {
    let mut rng = SplitMix64::new(0xc4_0004);
    for case in 0..CASES / 10 {
        let value = shapes(&mut rng);
        let tag = case as u64 % 14;
        let mut got = Mix::new(tag);
        got.fold(&value);
        assert_eq!(got.errors(), 0);
        let mut want = oracle::Mix::new(tag);
        want.fold(&value);
        assert_eq!(got.finish(), want.finish(), "case {case}");
    }
}

/// A synthetic per-system state: each system folds its own slice of values.
struct Synthetic(Vec<Shapes>);

impl SystemFold<N> for Synthetic {
    const SYSTEMS: Systems<N> = SYSTEMS;

    fn fold_systems(&self, mix: &mut [Mix; N]) {
        for (i, value) in self.0.iter().enumerate() {
            mix[i % N].fold(value);
            mix[(i * 7 + 3) % N].u64(i as u64);
        }
    }
}

#[test]
fn system_vector_matches_oracle() {
    let mut rng = SplitMix64::new(0xc4_0005);
    for case in 0..2_000 {
        let len = (rng.next_u64() % 40) as usize;
        let state = Synthetic((0..len).map(|_| shapes(&mut rng)).collect());
        let want = oracle::fold_all(|m| {
            for (i, value) in state.0.iter().enumerate() {
                m[i % N].fold(value);
                m[(i * 7 + 3) % N].u64(i as u64);
            }
        });
        assert_eq!(hash::system_hashes(&state).words, want, "case {case}");
    }
}

/// Two sides' rows over a shared tick range: unique ticks per side, some ticks on one side only,
/// rows shuffled, and seeded splits that start at a random tick and spread.
fn row_pair(rng: &mut SplitMix64) -> (Vec<TraceRow<N>>, Vec<TraceRow<N>>) {
    let start = rng.next_u64() % 1_000;
    let len = rng.next_u64() % 40;
    let split = (!rng.next_u64().is_multiple_of(3)).then(|| start + rng.next_u64() % (len + 1));
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for tick in start..start + len {
        let base = hashes(rng);
        let mut other = base;
        if split.is_some_and(|s| tick >= s) {
            for _ in 0..1 + rng.next_u64() % 3 {
                let i = (rng.next_u64() % N as u64) as usize;
                other.words[i] ^= 1 + rng.next_u64() % 1_000;
            }
        }
        let side = rng.next_u64() % 8;
        if side != 0 {
            left.push(TraceRow { tick, hashes: base });
        }
        if side != 1 {
            right.push(TraceRow { tick, hashes: other });
        }
    }
    for rows in [&mut left, &mut right] {
        for i in (1..rows.len()).rev() {
            let j = (rng.next_u64() % (i as u64 + 1)) as usize;
            rows.swap(i, j);
        }
    }
    (left, right)
}

#[test]
fn divergence_report_matches_oracle() {
    let mut rng = SplitMix64::new(0xc4_0006);
    for case in 0..CASES / 10 {
        let (left, right) = row_pair(&mut rng);
        let got = hash::diverged_systems(&SYSTEMS, &left, &right);
        let want = oracle::diverged_systems(&rows_to_oracle(&left), &rows_to_oracle(&right));
        // The oracle pairs one row per tick, so the comparison holds only while no tick repeats on a
        // side: every unpaired row must be a one-sided tick, never a surplus row at a shared tick.
        let one_sided = left.len() + right.len() - 2 * want.compared;
        assert_eq!(got.unmatched.len(), one_sided, "case {case}");
        assert!(
            got.unmatched.iter().all(|u| !u.tick_shared),
            "case {case}: unique ticks only"
        );
        assert_eq!(got.compared, want.compared, "case {case}");
        assert_eq!(got.last_agreed, want.last_agreed, "case {case}");
        let systems: Vec<(&str, u64)> = got.systems.iter().map(|d| (d.system, d.first_tick)).collect();
        let want_systems: Vec<(&str, u64)> = want.systems.iter().map(|d| (d.system, d.first_tick)).collect();
        assert_eq!(systems, want_systems, "case {case}");
        assert_eq!(got.list(), want.list(), "case {case}");
        let split = rng.next_u64() % 2_000;
        assert_eq!(
            hash::divergence_lines(split, "host", "seat1", &got),
            oracle::divergence_lines(split, "host", "seat1", &want),
            "case {case}"
        );
        if let (Some(l), Some(r)) = (left.first(), right.first()) {
            let (ol, or) = (to_oracle(&l.hashes), to_oracle(&r.hashes));
            assert_eq!(
                hash::desync_report(&SYSTEMS, l.tick, "a", &l.hashes, "b", &r.hashes),
                oracle::desync_report(l.tick, "a", &ol, "b", &or),
                "case {case}"
            );
            assert_eq!(SYSTEMS.first_diff(&l.hashes, &r.hashes), ol.first_diff(or));
            assert_eq!(SYSTEMS.fields(&l.hashes), ol.fields());
        }
    }
}

#[test]
fn system_names_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_0007);
    for case in 0..CASES / 10 {
        let mut got = hashes(&mut rng);
        let mut want = to_oracle(&got);
        let name = match rng.next_u64() % 4 {
            0 => "s13",
            _ => oracle::SYSTEM_NAMES[(rng.next_u64() % N as u64) as usize],
        };
        assert_eq!(SYSTEMS.index_of(name), oracle::SystemHashes::index_of(name));
        assert_eq!(SYSTEMS.get(&got, name), want.get(name), "case {case}");
        let w = rng.next_u64();
        SYSTEMS.set(&mut got, name, w);
        want.set(name, w);
        assert_eq!(got.words, want.words, "case {case}");
    }
}

#[test]
fn row_lines_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_0008);
    for case in 0..CASES / 10 {
        let row = TraceRow {
            tick: rng.next_u64() >> (rng.next_u64() % 64),
            hashes: hashes(&mut rng),
        };
        let peer = ["host", "seat1", "p-7"][case % 3];
        let line = hash::row_line(peer, &row);
        assert_eq!(line, oracle::row_line(peer, &row_to_oracle(&row)));
        // Prefixes, truncations, extra words and bad hex: both parsers agree on every variant.
        let mut variants = vec![
            line.clone(),
            format!("2026-10-23T10:00:00Z WARN {line}"),
            line[..line.len() - (rng.next_u64() % 40) as usize].to_string(),
            format!("{line}:00"),
            format!("{line} trailing"),
            line.replacen(':', ":g", 1),
            line.replacen("row ", "row  ", 1),
        ];
        let cut = (rng.next_u64() as usize) % line.len();
        variants.push(line[cut..].to_string());
        for text in &variants {
            let got = hash::parse_row_line::<N>(text);
            let want = oracle::parse_row_line(text);
            assert_eq!(
                got.map(|(p, r)| (p, row_to_oracle(&r))),
                want,
                "case {case}: {text:?}"
            );
        }
    }
}

#[test]
fn inject_plans_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_0009);
    let pieces = [
        "s00",
        "s04",
        "s12",
        "s13",
        " s07 ",
        "",
        "@",
        "#",
        "12",
        " 9 ",
        "x",
        "-1",
        "4294967296",
        "18446744073709551616",
    ];
    for case in 0..CASES / 10 {
        let mut text = String::new();
        for _ in 0..1 + rng.next_u64() % 5 {
            text.push_str(pieces[(rng.next_u64() % pieces.len() as u64) as usize]);
        }
        let got = hash::parse_inject(&SYSTEMS, &text).map(|p| (p.system, p.step, p.seat));
        let want = oracle::parse_inject(&text).map(|p| (p.system, p.step, p.seat));
        assert_eq!(got, want, "case {case}: {text:?}");
    }
}

#[test]
fn sampling_and_log_arm_match_oracle() {
    let mut rng = SplitMix64::new(0xc4_000a);
    let texts = [None, Some("0"), Some("1"), Some(" 60 "), Some("x"), Some("7")];
    for case in 0..CASES {
        let every = oracle::sample_every(texts[case % texts.len()]);
        let tick = rng.next_u64() % 10_000;
        assert_eq!(
            hash::should_sample(tick, every),
            oracle::should_sample(tick, every),
            "case {case}"
        );
    }
    let arm = SystemLogArm::new();
    let want = oracle::Armed::new();
    for case in 0..CASES / 10 {
        if rng.next_u64().is_multiple_of(4) {
            assert_eq!(arm.take(), want.take_system_log(), "case {case}");
        } else {
            let tick = rng.next_u64() % 500;
            arm.arm(tick);
            want.arm_system_log(tick);
        }
    }
}

// The partner's own synthetic checks, run against Regia with the generic system names.

#[test]
fn ring_keeps_its_capacity_and_serves_windows() {
    let mut ring = SystemRing::<N>::new();
    for tick in 1..=300u64 {
        ring.push(tick, SystemHashes { words: [tick; N] });
    }
    assert_eq!(ring.len(), hash::RING_TICKS);
    let rows = ring.window(300, 30);
    assert_eq!(rows.len(), 30);
    assert_eq!(rows[0].tick, 271);
    assert_eq!(rows[29].tick, 300);
    assert!(ring.window(30, 30).is_empty(), "scrolled out");
    assert_eq!(ring.window(300, 5000).len(), hash::MAX_TRACE_ROWS, "bounded");
}

#[test]
fn ring_rewind_replaces_the_tail() {
    let mut ring = SystemRing::<N>::new();
    for tick in 1..=10u64 {
        ring.push(tick, SystemHashes::default());
    }
    ring.push(6, SystemHashes { words: [9; N] });
    assert_eq!(ring.len(), 6);
    assert_eq!(ring.window(6, 1)[0].hashes.words[0], 9);
}

#[test]
fn row_lines_round_trip() {
    let mut hashes = SystemHashes::<N>::default();
    for (i, word) in hashes.words.iter_mut().enumerate() {
        *word = 0x0123_4567_89ab_cdef ^ (i as u64);
    }
    let row = TraceRow { tick: 4242, hashes };
    let line = hash::row_line("host", &row);
    let (peer, back) =
        hash::parse_row_line::<N>(&format!("2026-10-23T10:00:00Z WARN {line}")).expect("parses");
    assert_eq!(peer, "host");
    assert_eq!(back, row);
    assert!(hash::parse_row_line::<N>("lockstep systems row host 5 00:11").is_none());
}

#[test]
fn missing_rows_are_skipped_not_compared() {
    let mut a = SystemRing::<N>::new();
    let mut b = SystemRing::<N>::new();
    for tick in 1..=6u64 {
        a.push(tick, SystemHashes::default());
        if tick >= 4 {
            let mut h = SystemHashes::default();
            if tick == 5 {
                h.words[4] = 1;
            }
            b.push(tick, h);
        }
    }
    let report = hash::diverged_systems(&SYSTEMS, &a.window(6, 64), &b.window(6, 64));
    assert_eq!(report.compared, 3);
    assert_eq!(report.root().map(|d| (d.system, d.first_tick)), Some(("s04", 5)));
}

#[test]
fn inject_plans_parse() {
    let plan = hash::parse_inject(&SYSTEMS, " s04@120#2 ").expect("with seat");
    assert_eq!((plan.system, plan.step, plan.seat), ("s04", 120, Some(2)));
    let plan = hash::parse_inject(&SYSTEMS, "s00@7").expect("no seat");
    assert_eq!((plan.system, plan.step, plan.seat), ("s00", 7, None));
    assert!(hash::parse_inject(&SYSTEMS, "nonsense@7").is_none());
    assert!(hash::parse_inject(&SYSTEMS, "s04").is_none());
    assert!(hash::parse_inject(&SYSTEMS, "s04@x").is_none());
}

#[test]
fn float_identity_ignores_zero_sign_and_nan_payload_only() {
    use hash::{canonical_f32_bits, canonical_f64_bits};
    assert_eq!(canonical_f32_bits(-0.0), canonical_f32_bits(0.0));
    assert_eq!(canonical_f32_bits(0.0), 0);
    assert_eq!(canonical_f32_bits(f32::from_bits(0x7fc0_0001)), 0x7fc0_0000);
    assert_eq!(canonical_f32_bits(f32::from_bits(0xffa0_1234)), 0x7fc0_0000);
    for v in [
        1.0f32,
        -1.0,
        f32::MIN_POSITIVE / 2.0,
        f32::INFINITY,
        f32::NEG_INFINITY,
        1.0e-30,
    ] {
        assert_eq!(canonical_f32_bits(v), v.to_bits());
    }
    assert_ne!(
        canonical_f32_bits(f32::INFINITY),
        canonical_f32_bits(f32::NEG_INFINITY)
    );
    assert_eq!(canonical_f64_bits(-0.0), 0);
    assert_eq!(
        canonical_f64_bits(f64::from_bits(0x7ff0_0000_0000_0001)),
        0x7ff8_0000_0000_0000
    );
    assert_eq!(canonical_f64_bits(2.5), 2.5f64.to_bits());
}
